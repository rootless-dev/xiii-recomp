//! Clocks and calendar time.
//!
//! `GetTickCount`, `timeGetTime` and the performance counter share one
//! monotonic host clock that starts at process creation (plus a fixed
//! uptime, so tick values are never near zero). Local time follows the
//! host time zone; `GetTimeZoneInformation` reports the current offset
//! without daylight-saving rules.

use std::time::{Duration, Instant, SystemTime as HostTime, UNIX_EPOCH};

use super::{ERROR_INVALID_PARAMETER, ERROR_PRIVILEGE_NOT_HELD, write_u32s};
use crate::mem::{Fault, GuestMemory};
use crate::win32::abi::{Ctx, stdcall};
use crate::win32::table::HostTable;

/// Performance counter ticks per second.
pub const PERFORMANCE_FREQUENCY: u64 = 10_000_000;
/// Reported time since boot when the process starts.
const UPTIME_AT_START: Duration = Duration::from_secs(600);
/// 100 ns intervals between 1601-01-01 and 1970-01-01.
const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;

pub fn register(t: &mut HostTable) {
    let k = "kernel32";
    t.add(k, "GetTickCount", stdcall!(get_tick_count));
    t.add(k, "QueryPerformanceCounter", stdcall!(query_performance_counter));
    t.add(k, "QueryPerformanceFrequency", stdcall!(query_performance_frequency));
    t.add(k, "GetSystemTime", stdcall!(get_system_time));
    t.add(k, "GetSystemTimeAsFileTime", stdcall!(get_system_time_as_file_time));
    t.add(k, "GetLocalTime", stdcall!(get_local_time));
    t.add(k, "SetLocalTime", stdcall!(set_local_time));
    t.add(k, "SetSystemTime", stdcall!(set_local_time));
    t.add(k, "FileTimeToSystemTime", stdcall!(file_time_to_system_time));
    t.add(k, "SystemTimeToFileTime", stdcall!(system_time_to_file_time));
    t.add(k, "FileTimeToLocalFileTime", stdcall!(file_time_to_local_file_time));
    t.add(k, "LocalFileTimeToFileTime", stdcall!(local_file_time_to_file_time));
    t.add(k, "CompareFileTime", stdcall!(compare_file_time));
    t.add(k, "GetTimeZoneInformation", stdcall!(get_time_zone_information));
}

/// Milliseconds on the process clock (`GetTickCount`, `timeGetTime`).
pub fn tick_count(start: Instant) -> u32 {
    (start.elapsed() + UPTIME_AT_START).as_millis() as u32
}

fn performance_counter(start: Instant) -> u64 {
    let elapsed = start.elapsed() + UPTIME_AT_START;
    elapsed.as_secs() * PERFORMANCE_FREQUENCY + u64::from(elapsed.subsec_nanos()) / (1_000_000_000 / PERFORMANCE_FREQUENCY)
}

/// The Win32 `SYSTEMTIME` structure (16 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SystemTime {
    pub year: u16,
    pub month: u16,
    pub day_of_week: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
    pub milliseconds: u16,
}

impl SystemTime {
    pub fn read(mem: &GuestMemory, ptr: u32) -> Result<Self, Fault> {
        let b = mem.read_bytes(ptr, 16)?;
        let f = |i: usize| u16::from_le_bytes([b[i * 2], b[i * 2 + 1]]);
        Ok(SystemTime {
            year: f(0),
            month: f(1),
            day_of_week: f(2),
            day: f(3),
            hour: f(4),
            minute: f(5),
            second: f(6),
            milliseconds: f(7),
        })
    }

    pub fn write(&self, mem: &GuestMemory, ptr: u32) -> Result<(), Fault> {
        let fields = [
            self.year,
            self.month,
            self.day_of_week,
            self.day,
            self.hour,
            self.minute,
            self.second,
            self.milliseconds,
        ];
        let bytes: Vec<u8> = fields.iter().flat_map(|f| f.to_le_bytes()).collect();
        mem.write_bytes(ptr, &bytes)
    }

    /// Calendar fields of a `FILETIME` value.
    pub fn from_file_time(ft: u64) -> Option<Self> {
        if ft >= 0x8000_0000_0000_0000 {
            return None;
        }
        let ms_total = ft / 10_000;
        let days = (ms_total / 86_400_000) as i64;
        let ms_of_day = ms_total % 86_400_000;
        // Day 0 is 1601-01-01, a Monday.
        let (year, month, day) = civil_from_days(days - DAYS_1601_TO_1970);
        Some(SystemTime {
            year: year as u16,
            month: month as u16,
            day_of_week: ((days + 1) % 7) as u16,
            day: day as u16,
            hour: (ms_of_day / 3_600_000) as u16,
            minute: (ms_of_day / 60_000 % 60) as u16,
            second: (ms_of_day / 1000 % 60) as u16,
            milliseconds: (ms_of_day % 1000) as u16,
        })
    }

    pub fn to_file_time(&self) -> Option<u64> {
        let valid = (1601..=30827).contains(&self.year)
            && (1..=12).contains(&self.month)
            && self.day >= 1
            && self.day <= days_in_month(self.year.into(), self.month.into())
            && self.hour < 24
            && self.minute < 60
            && self.second < 60
            && self.milliseconds < 1000;
        if !valid {
            return None;
        }
        let days = days_from_civil(self.year.into(), self.month.into(), self.day.into()) + DAYS_1601_TO_1970;
        let ms = days as u64 * 86_400_000
            + u64::from(self.hour) * 3_600_000
            + u64::from(self.minute) * 60_000
            + u64::from(self.second) * 1000
            + u64::from(self.milliseconds);
        Some(ms * 10_000)
    }
}

const DAYS_1601_TO_1970: i64 = 134_774;

fn days_in_month(year: i64, month: i64) -> u16 {
    match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Current UTC time as a `FILETIME` value.
pub fn now_file_time() -> u64 {
    let since = HostTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    FILETIME_UNIX_EPOCH + since.as_secs() * 10_000_000 + u64::from(since.subsec_nanos()) / 100
}

/// Seconds east of UTC of the host time zone at Unix time `secs`.
fn utc_offset_at(secs: i64) -> i64 {
    let t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return 0;
    }
    tm.tm_gmtoff as i64
}

fn file_time_offset(ft: u64) -> i64 {
    let secs = (ft as i64 - FILETIME_UNIX_EPOCH as i64) / 10_000_000;
    utc_offset_at(secs) * 10_000_000
}

pub fn local_time() -> SystemTime {
    let utc = now_file_time();
    let local = (utc as i64 + file_time_offset(utc)) as u64;
    SystemTime::from_file_time(local).unwrap_or_default()
}

fn get_tick_count(ctx: &mut Ctx) -> u32 {
    tick_count(ctx.process.start)
}

fn query_performance_counter(ctx: &mut Ctx, out: u32) -> Result<bool, Fault> {
    ctx.mem().write_u64(out, performance_counter(ctx.process.start))?;
    Ok(true)
}

fn query_performance_frequency(ctx: &mut Ctx, out: u32) -> Result<bool, Fault> {
    ctx.mem().write_u64(out, PERFORMANCE_FREQUENCY)?;
    Ok(true)
}

fn get_system_time(ctx: &mut Ctx, out: u32) -> Result<(), Fault> {
    SystemTime::from_file_time(now_file_time()).unwrap_or_default().write(ctx.mem(), out)
}

fn get_system_time_as_file_time(ctx: &mut Ctx, out: u32) -> Result<(), Fault> {
    ctx.mem().write_u64(out, now_file_time())
}

fn get_local_time(ctx: &mut Ctx, out: u32) -> Result<(), Fault> {
    local_time().write(ctx.mem(), out)
}

/// The host clock is not the guest's to change.
fn set_local_time(ctx: &mut Ctx, _time: u32) -> bool {
    ctx.fail(ERROR_PRIVILEGE_NOT_HELD, false)
}

fn file_time_to_system_time(ctx: &mut Ctx, ft: u32, st: u32) -> Result<bool, Fault> {
    match SystemTime::from_file_time(ctx.mem().read_u64(ft)?) {
        Some(t) => {
            t.write(ctx.mem(), st)?;
            Ok(true)
        }
        None => Ok(ctx.fail(ERROR_INVALID_PARAMETER, false)),
    }
}

fn system_time_to_file_time(ctx: &mut Ctx, st: u32, ft: u32) -> Result<bool, Fault> {
    match SystemTime::read(ctx.mem(), st)?.to_file_time() {
        Some(value) => {
            ctx.mem().write_u64(ft, value)?;
            Ok(true)
        }
        None => Ok(ctx.fail(ERROR_INVALID_PARAMETER, false)),
    }
}

fn file_time_to_local_file_time(ctx: &mut Ctx, utc: u32, local: u32) -> Result<bool, Fault> {
    let value = ctx.mem().read_u64(utc)?;
    ctx.mem().write_u64(local, (value as i64 + file_time_offset(value)) as u64)?;
    Ok(true)
}

fn local_file_time_to_file_time(ctx: &mut Ctx, local: u32, utc: u32) -> Result<bool, Fault> {
    let value = ctx.mem().read_u64(local)?;
    ctx.mem().write_u64(utc, (value as i64 - file_time_offset(value)) as u64)?;
    Ok(true)
}

fn compare_file_time(ctx: &mut Ctx, a: u32, b: u32) -> Result<i32, Fault> {
    let (a, b) = (ctx.mem().read_u64(a)?, ctx.mem().read_u64(b)?);
    Ok(a.cmp(&b) as i32)
}

/// Fills a `TIME_ZONE_INFORMATION` (172 bytes) with the current offset and
/// no daylight-saving rule; returns `TIME_ZONE_ID_UNKNOWN`.
fn get_time_zone_information(ctx: &mut Ctx, info: u32) -> Result<u32, Fault> {
    let offset = utc_offset_at(HostTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64);
    let mem = ctx.mem();
    mem.fill(info, 172, 0)?;
    write_u32s(mem, info, &[(-offset / 60) as i32 as u32])?;
    let name: Vec<u16> = "Local Standard Time".encode_utf16().collect();
    mem.write_wstr(info + 4, &name)?;
    let daylight: Vec<u16> = "Local Daylight Time".encode_utf16().collect();
    mem.write_wstr(info + 88, &daylight)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::testing::TestEnv;

    #[test]
    fn calendar_conversions() {
        let t = SystemTime { year: 2003, month: 11, day_of_week: 3, day: 26, hour: 15, minute: 4, second: 5, milliseconds: 678 };
        let ft = t.to_file_time().unwrap();
        assert_eq!(SystemTime::from_file_time(ft).unwrap(), t);
        let epoch = SystemTime::from_file_time(FILETIME_UNIX_EPOCH).unwrap();
        assert_eq!((epoch.year, epoch.month, epoch.day, epoch.day_of_week), (1970, 1, 1, 4));
        let first = SystemTime::from_file_time(0).unwrap();
        assert_eq!((first.year, first.month, first.day, first.day_of_week), (1601, 1, 1, 1));
        let leap = SystemTime { year: 2000, month: 2, day: 29, ..Default::default() };
        assert!(leap.to_file_time().is_some());
        let bad = SystemTime { year: 2001, month: 2, day: 29, ..Default::default() };
        assert!(bad.to_file_time().is_none());
    }

    #[test]
    fn clocks() {
        let mut env = TestEnv::new();
        let t0 = env.call("kernel32", "GetTickCount", &[]);
        assert!(t0 >= 600_000);
        let freq = env.alloc(8);
        assert_eq!(env.call("kernel32", "QueryPerformanceFrequency", &[freq]), 1);
        assert_eq!(env.mem().read_u64(freq).unwrap(), PERFORMANCE_FREQUENCY);
        let c1 = env.alloc(8);
        let c2 = env.alloc(8);
        env.call("kernel32", "QueryPerformanceCounter", &[c1]);
        std::thread::sleep(Duration::from_millis(2));
        env.call("kernel32", "QueryPerformanceCounter", &[c2]);
        let delta = env.mem().read_u64(c2).unwrap() - env.mem().read_u64(c1).unwrap();
        assert!(delta >= 20_000, "{delta}");
        assert!(env.call("kernel32", "GetTickCount", &[]) >= t0);
    }

    #[test]
    fn system_and_file_time() {
        let mut env = TestEnv::new();
        let ft = env.alloc(8);
        env.call("kernel32", "GetSystemTimeAsFileTime", &[ft]);
        let st = env.alloc(16);
        assert_eq!(env.call("kernel32", "FileTimeToSystemTime", &[ft, st]), 1);
        let now = SystemTime::read(env.mem(), st).unwrap();
        assert!(now.year >= 2024);
        let st2 = env.alloc(16);
        env.call("kernel32", "GetSystemTime", &[st2]);
        assert_eq!(SystemTime::read(env.mem(), st2).unwrap().year, now.year);
        let back = env.alloc(8);
        assert_eq!(env.call("kernel32", "SystemTimeToFileTime", &[st, back]), 1);
        assert_eq!(env.mem().read_u64(back).unwrap() / 10_000, env.mem().read_u64(ft).unwrap() / 10_000);
        let local = env.alloc(8);
        assert_eq!(env.call("kernel32", "FileTimeToLocalFileTime", &[ft, local]), 1);
        let utc = env.alloc(8);
        assert_eq!(env.call("kernel32", "LocalFileTimeToFileTime", &[local, utc]), 1);
        assert_eq!(env.mem().read_u64(utc).unwrap(), env.mem().read_u64(ft).unwrap());
        assert_eq!(env.call("kernel32", "CompareFileTime", &[ft, local]) as i32, (env.mem().read_u64(ft).unwrap().cmp(&env.mem().read_u64(local).unwrap())) as i32);
        assert_eq!(env.call("kernel32", "CompareFileTime", &[ft, ft]), 0);
        let lt = env.alloc(16);
        env.call("kernel32", "GetLocalTime", &[lt]);
        assert!(SystemTime::read(env.mem(), lt).unwrap().year >= 2024);
        let tzi = env.alloc(172);
        assert_eq!(env.call("kernel32", "GetTimeZoneInformation", &[tzi]), 0);
        assert_eq!(env.read_wstr(tzi + 4), "Local Standard Time");
        assert_eq!(env.call("kernel32", "SetLocalTime", &[lt]), 0);
    }
}
