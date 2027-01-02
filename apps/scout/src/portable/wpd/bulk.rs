//! One outstanding read per device. Only owned metadata crosses the callback boundary.
use super::{BATCH, Metadata, decode, text};
use std::{
    collections::HashMap,
    sync::mpsc::{self, RecvTimeoutError, SyncSender},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Devices::PortableDevices::*,
        Foundation::E_FAIL,
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, StructuredStorage::*},
            Variant::VT_LPWSTR,
        },
    },
    core::{GUID, HRESULT, Ref, Result, implement},
};

type Rows = HashMap<String, Option<Metadata>>;

enum Event {
    Row(String, Option<Metadata>),
    End(HRESULT),
}

#[implement(IPortableDevicePropertiesBulkCallback)]
struct Callback(SyncSender<Event>);

impl IPortableDevicePropertiesBulkCallback_Impl for Callback_Impl {
    fn OnStart(&self, _: *const GUID) -> Result<()> {
        Ok(())
    }

    fn OnProgress(
        &self,
        _: *const GUID,
        results: Ref<IPortableDeviceValuesCollection>,
    ) -> Result<()> {
        let results = results.ok()?;
        let mut count = 0;
        // SAFETY: WPD owns the live collection for this call. GetCount writes one DWORD.
        unsafe { results.GetCount(&mut count as *mut u32)? };
        for index in 0..count.min(BATCH as u32) {
            // SAFETY: index is within this callback's collection.
            let values = unsafe { results.GetAt(index)? };
            if let Some(id) = text(&values, &WPD_OBJECT_ID)
                && let Ok(row) = decode(&values)
            {
                self.0.try_send(Event::Row(id, row)).map_err(|_| E_FAIL)?;
            }
        }
        Ok(())
    }

    fn OnEnd(&self, _: *const GUID, status: HRESULT) -> Result<()> {
        self.0.try_send(Event::End(status)).map_err(|_| E_FAIL)?;
        Ok(())
    }
}

fn object_ids(ids: &[String]) -> Result<IPortableDevicePropVariantCollection> {
    // SAFETY: worker COM is initialized. Add copies each converted string before drop.
    unsafe {
        let list: IPortableDevicePropVariantCollection = CoCreateInstance(
            &PortableDevicePropVariantCollection,
            None,
            CLSCTX_INPROC_SERVER,
        )?;
        for id in ids {
            // PROPVARIANT::from produces VT_BSTR. WPD expects VT_LPWSTR.
            let mut value = PROPVARIANT::default();
            PropVariantChangeType(
                &mut value,
                &PROPVARIANT::from(id.as_str()),
                PVCHF_DEFAULT,
                VT_LPWSTR,
            )?;
            list.Add(&value)?;
        }
        Ok(list)
    }
}

fn request(
    bulk: &IPortableDevicePropertiesBulk,
    keys: &IPortableDeviceKeyCollection,
    ids: &[String],
    mut stopped: impl FnMut() -> bool,
) -> Result<Rows> {
    let list = object_ids(ids)?;
    // Allow synchronous callbacks during Start, including the final status.
    let (tx, rx) = mpsc::sync_channel(BATCH + 1);
    let callback: IPortableDevicePropertiesBulkCallback = Callback(tx).into();
    // SAFETY: request inputs stay alive through completion or cancellation.
    let context = unsafe { bulk.QueueGetValuesByObjectList(&list, keys, &callback)? };
    let mut rows = Rows::new();
    // Poll for popup closure and fall back if a driver never sends OnEnd.
    const POLL: Duration = Duration::from_millis(50);
    const LIMIT: Duration = Duration::from_secs(10);
    let start = Instant::now();
    // SAFETY: context belongs to this newly queued operation.
    if unsafe { bulk.Start(&context) }.is_ok() {
        while !stopped() && start.elapsed() < LIMIT {
            match rx.recv_timeout(POLL) {
                Ok(Event::Row(id, row)) => {
                    if !ids.contains(&id) || rows.insert(id, row).is_some() {
                        break;
                    }
                }
                Ok(Event::End(status)) => return status.ok().map(|_| rows),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }
    // SAFETY: cancel only our request. Late callbacks have no access to the visitor.
    let _ = unsafe { bulk.Cancel(&context) };
    Err(E_FAIL.into())
}

pub(super) fn fetch(
    bulk: &mut Option<IPortableDevicePropertiesBulk>,
    keys: &IPortableDeviceKeyCollection,
    ids: &[String],
    stopped: impl FnMut() -> bool,
) -> Rows {
    if ids.len() < 2 {
        return Rows::new();
    }
    let Some(reader) = bulk else {
        return Rows::new();
    };
    let rows = request(reader, keys, ids, stopped).unwrap_or_default();
    // Retry missing IDs individually. Don't keep paying for failed batches.
    if rows.len() != ids.len() {
        *bulk = None;
    }
    rows
}

#[cfg(test)]
mod tests;
