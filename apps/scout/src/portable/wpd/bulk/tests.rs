use super::*;
use crate::portable::{Apartment, COINIT_MULTITHREADED, wpd::object_keys};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use windows::{
    Win32::Foundation::{E_NOTIMPL, S_OK},
    core::{HSTRING, PCWSTR},
};

// Exercise the actual WPD collections and callback ABI without opening hardware.
// The stub is called synchronously by the test thread only.
#[implement(IPortableDevicePropertiesBulk)]
struct Device {
    callback: RefCell<Option<IPortableDevicePropertiesBulkCallback>>,
    calls: Rc<Cell<usize>>,
    cancelled: Rc<Cell<bool>>,
    returned: usize,
    status: HRESULT,
}

impl IPortableDevicePropertiesBulk_Impl for Device_Impl {
    fn QueueGetValuesByObjectList(
        &self,
        ids: Ref<IPortableDevicePropVariantCollection>,
        _: Ref<IPortableDeviceKeyCollection>,
        callback: Ref<IPortableDevicePropertiesBulkCallback>,
    ) -> Result<GUID> {
        let ids = ids.ok()?;
        let mut count = 0;
        // SAFETY: live request collection with space for its output count.
        unsafe {
            ids.GetCount(&mut count as *mut u32)?;
            if count != BATCH as u32 || ids.GetType()? != VT_LPWSTR.0 {
                return Err(E_FAIL.into());
            }
            for i in 0..count {
                let mut value = PROPVARIANT::default();
                ids.GetAt(i, &mut value as *mut PROPVARIANT)?;
                if value.to_string() != i.to_string() {
                    return Err(E_FAIL.into());
                }
            }
        }
        self.calls.set(self.calls.get() + 1);
        self.callback.replace(Some(callback.ok()?.clone()));
        Ok(GUID::zeroed())
    }

    fn Start(&self, context: *const GUID) -> Result<()> {
        let callback = self.callback.take().ok_or(E_FAIL)?;
        // SAFETY: live callback and context from the request, COM initialized by test.
        unsafe {
            callback.OnStart(context)?;
            let rows: IPortableDeviceValuesCollection =
                CoCreateInstance(&PortableDeviceValuesCollection, None, CLSCTX_INPROC_SERVER)?;
            for i in (0..self.returned).rev() {
                let values: IPortableDeviceValues =
                    CoCreateInstance(&PortableDeviceValues, None, CLSCTX_INPROC_SERVER)?;
                values.SetStringValue(&WPD_OBJECT_ID, &HSTRING::from(i.to_string()))?;
                values.SetStringValue(&WPD_OBJECT_NAME, &HSTRING::from(format!("file-{i}")))?;
                values.SetGuidValue(&WPD_OBJECT_CONTENT_TYPE, &WPD_CONTENT_TYPE_IMAGE)?;
                values.SetBoolValue(&WPD_OBJECT_ISHIDDEN, i == 0)?;
                rows.Add(&values)?;
                if i == BATCH / 2 || i == 0 {
                    callback.OnProgress(context, &rows)?;
                    rows.Clear()?;
                }
            }
            callback.OnEnd(context, self.status)
        }
    }

    fn Cancel(&self, _: *const GUID) -> Result<()> {
        self.cancelled.set(true);
        Ok(())
    }

    fn QueueGetValuesByObjectFormat(
        &self,
        _: *const GUID,
        _: &PCWSTR,
        _: u32,
        _: Ref<IPortableDeviceKeyCollection>,
        _: Ref<IPortableDevicePropertiesBulkCallback>,
    ) -> Result<GUID> {
        Err(E_NOTIMPL.into())
    }
    fn QueueSetValuesByObjectList(
        &self,
        _: Ref<IPortableDeviceValuesCollection>,
        _: Ref<IPortableDevicePropertiesBulkCallback>,
    ) -> Result<GUID> {
        Err(E_NOTIMPL.into())
    }
}

fn run(count: usize, status: HRESULT, stop: bool) -> anyhow::Result<Rows> {
    let _com = Apartment::start(COINIT_MULTITHREADED)?;
    let keys = object_keys()?;
    let ids: Vec<_> = (0..BATCH).map(|i| i.to_string()).collect();
    let calls = Rc::new(Cell::new(0));
    let cancelled = Rc::new(Cell::new(false));
    let mut reader = Some(
        Device {
            callback: RefCell::default(),
            calls: calls.clone(),
            cancelled: cancelled.clone(),
            returned: count,
            status,
        }
        .into(),
    );
    assert!(fetch(&mut reader, &keys, &ids[..1], || false).is_empty());
    let rows = fetch(&mut reader, &keys, &ids, || stop);
    assert_eq!(calls.get(), 1);
    assert_eq!(cancelled.get(), stop);
    assert_eq!(reader.is_some(), rows.len() == BATCH);
    if reader.is_none() {
        assert!(fetch(&mut reader, &keys, &ids, || false).is_empty());
    }
    Ok(rows)
}

#[test]
fn one_request_handles_a_full_batch_in_reverse_order() -> anyhow::Result<()> {
    let rows = run(BATCH, S_OK, false)?;
    assert_eq!(rows.len(), BATCH);
    assert!(rows["0"].is_none());
    for i in 1..BATCH {
        assert_eq!(
            rows[&i.to_string()].as_ref().unwrap().name,
            format!("file-{i}")
        );
    }
    Ok(())
}

#[test]
fn incomplete_or_failed_batches_disable_bulk_for_this_device() -> anyhow::Result<()> {
    let rows = run(BATCH - 1, S_OK, false)?;
    assert_eq!(rows.len(), BATCH - 1);
    assert!(!rows.contains_key(&(BATCH - 1).to_string()));
    assert!(run(BATCH, E_FAIL, false)?.is_empty());
    Ok(())
}

#[test]
fn stopping_cancels_without_publishing_buffered_rows() -> anyhow::Result<()> {
    assert!(run(BATCH, S_OK, true)?.is_empty());
    Ok(())
}
