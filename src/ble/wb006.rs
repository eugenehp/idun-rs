//! The Bluetooth layer over `webbluetooth` 0.0.6. See [`super`] for the contract.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, Result};
use log::{info, warn};
use uuid::Uuid;
use webbluetooth::chooser::{Candidate, FirstMatch};
use webbluetooth::stream::{BoxStream, StreamExt};
use webbluetooth::{
    Bluetooth, BluetoothDevice, DeviceFilter, DisconnectEvents, Grant, LeScanOptions,
    RemoteGattCharacteristic, RemoteGattServer, RequestDeviceOptions,
};

use super::{Filter, Found};

// The adapter session is `Bluetooth::shared()`: one per process, cloned by
// every caller. It has to be shared, because a device is only usable through
// the session that found it, and a caller may well scan with one client and
// connect with another.
//
// `Uuid`s are passed to webbluetooth as they are, without conversion, through
// its `uuid` feature.

fn device_filter(filter: &Filter) -> Result<DeviceFilter> {
    let mut f = DeviceFilter::new();
    if let Some(service) = filter.service {
        f = f.service(service)?;
    }
    if let Some(prefix) = &filter.name_prefix {
        f = f.name_prefix(prefix);
    }
    Ok(f)
}

/// What a grant covers: `services`, and no manufacturer data.
///
/// A Web Bluetooth grant covers exactly the services it lists, and
/// `get_primary_service` refuses everything else.
fn grant(services: &[Uuid]) -> Result<Grant> {
    let mut grant = Grant::new();
    for &service in services {
        grant = grant.service(service)?;
    }
    Ok(grant)
}

// ── Adapter ───────────────────────────────────────────────────────────────────

/// Waits for the adapter's first state report.
pub(crate) async fn ready() -> Result<()> {
    Bluetooth::shared()
        .availability()
        .await
        .context("Bluetooth is not usable")?;
    Ok(())
}

/// Scan options matching any of `filters`.
fn scan_options(filters: &[Filter]) -> Result<LeScanOptions> {
    let mut options = LeScanOptions::new();
    for filter in filters {
        options = options.filter(device_filter(filter)?);
    }
    Ok(options)
}

/// Every device matching any of `filters` that advertises within `window`,
/// each adopted with a grant for `services`.
pub(crate) async fn scan(
    filters: &[Filter],
    window: Duration,
    services: &[Uuid],
) -> Result<Vec<Found>> {
    let bluetooth = Bluetooth::shared();
    // A scan grants nothing, so this is only about matching.
    let options = scan_options(filters)?;
    let mut scan = bluetooth.request_le_scan(options).await?;

    // A device advertises repeatedly; keyed by id, each one is kept once.
    let mut seen: BTreeMap<String, Candidate> = BTreeMap::new();
    let _ = tokio::time::timeout(window, async {
        while let Some(candidate) = scan.next().await {
            if !seen.contains_key(&candidate.id) {
                info!("scan: found {} id={}", candidate.label(), candidate.id);
            }
            seen.insert(candidate.id.clone(), candidate);
        }
    })
    .await;
    scan.stop(); // stop the radio before connecting to anything

    // A scan grants nothing, so each sighting is adopted into a device with
    // the grant it will need once connected.
    let grant = grant(services)?;
    let mut found = vec![];
    for (id, candidate) in seen {
        let name = candidate.label().to_owned();
        match bluetooth.adopt_candidate(&candidate, grant.clone()).await {
            Ok(device) => found.push(Found {
                name,
                id,
                device: Device(device),
            }),
            Err(e) => warn!("scan: {name} ({id}) could not be adopted: {e}"),
        }
    }
    Ok(found)
}

/// The first device matching any of `filters` to advertise, granted
/// `services`.
///
/// `FirstMatch` returns as soon as something matching advertises, so
/// `timeout` is a deadline rather than a fixed scan window. In a browser this
/// is the page's device chooser.
pub(crate) async fn request_first(
    filters: &[Filter],
    services: &[Uuid],
    timeout: Duration,
) -> Result<Device> {
    let mut options = RequestDeviceOptions::new();
    for filter in filters {
        options = options.filter(device_filter(filter)?);
    }
    for &service in services {
        options = options.optional_service(service)?;
    }
    let chooser = FirstMatch::with_timeout(timeout);
    let device = Bluetooth::shared()
        .request_device_with(options, &chooser)
        .await?;
    Ok(Device(device))
}

// ── Sightings ─────────────────────────────────────────────────────────────────
//
// For a crate that matches on more than a scan filter can say (a substring of
// the name, manufacturer data), and so takes every advertisement in, merges
// them per device, and decides afterwards.

// ── Device and GATT ───────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub(crate) struct Device(BluetoothDevice);

impl Device {
    pub fn id(&self) -> String {
        self.0.id().to_owned()
    }

    pub fn name(&self) -> Option<String> {
        self.0.name()
    }

    /// No deadline of its own: it waits for the device to come into range for
    /// as long as that takes.
    pub async fn connect(&self) -> Result<()> {
        Ok(self.0.gatt().connect().await?)
    }

    pub fn link(&self) -> Link {
        Link(self.0.gatt())
    }

    /// Fires when the link drops — often sooner than the notification streams
    /// close.
    pub fn disconnects(&self) -> Disconnects {
        Disconnects(self.0.watch_disconnect())
    }
}

#[derive(Clone)]
pub(crate) struct Link(RemoteGattServer);

impl Link {
    pub fn connected(&self) -> bool {
        self.0.connected()
    }

    pub fn disconnect(&self) {
        self.0.disconnect();
    }

    /// Every characteristic of every service the grant covers.
    pub async fn characteristics(&self) -> Result<Vec<Char>> {
        let chars = self.0.get_characteristics().await?;
        Ok(chars.into_iter().map(Char).collect())
    }
}

#[derive(Clone)]
pub(crate) struct Char(RemoteGattCharacteristic);

impl Char {
    pub fn uuid(&self) -> Uuid {
        Uuid::from(*self.0.uuid())
    }

    /// Subscribes, and tags each value with this characteristic's UUID.
    pub async fn notifications(&self) -> Result<Notifications> {
        let uuid = self.uuid();
        let values = self.0.start_notifications().await?;
        Ok(Notifications(
            values.map(move |value| (uuid, value)).boxed(),
        ))
    }

    pub async fn read(&self) -> Result<Vec<u8>> {
        Ok(self.0.read_value().await?)
    }

    pub async fn write_without_response(&self, value: &[u8]) -> Result<()> {
        Ok(self.0.write_value_without_response(value).await?)
    }
}

pub(crate) struct Notifications(BoxStream<'static, (Uuid, Vec<u8>)>);

impl Notifications {
    pub async fn next(&mut self) -> Option<(Uuid, Vec<u8>)> {
        self.0.next().await
    }
}

pub(crate) struct Disconnects(DisconnectEvents);

impl Disconnects {
    pub async fn next(&mut self) -> Option<()> {
        self.0.next().await
    }
}
