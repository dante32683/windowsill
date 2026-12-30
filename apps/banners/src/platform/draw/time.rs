//! Platform clock conversion for old notices; age wording stays pure.
use banners::relative_time;
use windows::{
    Win32::{
        Foundation::{E_INVALIDARG, FILETIME, SYSTEMTIME},
        System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTimeEx},
    },
    core::{Error, Result},
};

pub(super) fn label(created: i64, sample: i64) -> Result<String> {
    if sample.saturating_sub(created) < relative_time::DAY_MS {
        return Ok(relative_time::format(created, sample, 0, 0));
    }
    // Windows FILETIME: 100 ns ticks since 1601; notices use Unix milliseconds.
    const UNIX_EPOCH_OFFSET_MS: i128 = 11_644_473_600_000;
    const TICKS_PER_MS: i128 = 10_000;
    let ticks = (i128::from(created) + UNIX_EPOCH_OFFSET_MS) * TICKS_PER_MS;
    let ticks = u64::try_from(ticks).map_err(|_| Error::from_hresult(E_INVALIDARG))?;
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // SAFETY: both calls fill valid output structs; None selects the system time zone.
    unsafe {
        FileTimeToSystemTime(&file, &mut utc)?;
        SystemTimeToTzSpecificLocalTimeEx(None, &utc, &mut local)?;
    }
    Ok(relative_time::format(
        created,
        sample,
        local.wHour,
        local.wMinute,
    ))
}
