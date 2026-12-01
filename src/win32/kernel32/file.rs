//! Files, directories, standard handles and file mappings.
//!
//! File mapping views are private copies: `MapViewOfFile` reads the file
//! into a fresh guest region, and changes made through a view are neither
//! written back nor shared with other views of the same mapping.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use super::time::now_file_time;
use super::{Enc, copy_out, put_u32, write_u32s};
use super::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_DIR_NOT_EMPTY, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND,
    ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NEGATIVE_SEEK, ERROR_NOACCESS, ERROR_NO_MORE_FILES,
    ERROR_NOT_ENOUGH_MEMORY, ERROR_PATH_NOT_FOUND,
};
use crate::mem::{Fault, MEM_COMMIT, MEM_MAPPED, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE};
use crate::win32::abi::{Ctx, stdcall};
use crate::win32::fs::DirEntry;
use crate::win32::handles::{
    CURRENT_PROCESS, CURRENT_THREAD, FileObject, FindState, INVALID_HANDLE_VALUE, Mapping, Object, StdStream,
};
use crate::win32::table::HostTable;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const GENERIC_ALL: u32 = 0x1000_0000;
const FILE_READ_DATA: u32 = 1;
const FILE_WRITE_DATA: u32 = 2;
const FILE_APPEND_DATA: u32 = 4;

const CREATE_NEW: u32 = 1;
const CREATE_ALWAYS: u32 = 2;
const OPEN_EXISTING: u32 = 3;
const OPEN_ALWAYS: u32 = 4;
const TRUNCATE_EXISTING: u32 = 5;

const FILE_ATTRIBUTE_READONLY: u32 = 0x01;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
const INVALID_FILE_ATTRIBUTES: u32 = 0xFFFF_FFFF;
const INVALID_SET_FILE_POINTER: u32 = 0xFFFF_FFFF;

const FILE_TYPE_UNKNOWN: u32 = 0;
const FILE_TYPE_DISK: u32 = 1;
const FILE_TYPE_CHAR: u32 = 2;

const DRIVE_NO_ROOT_DIR: u32 = 1;
const DRIVE_FIXED: u32 = 3;
const DRIVE_CDROM: u32 = 5;
const STD_INPUT_HANDLE: u32 = -10i32 as u32;
const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
const STD_ERROR_HANDLE: u32 = -12i32 as u32;
const DUPLICATE_CLOSE_SOURCE: u32 = 1;
const ERROR_GEN_FAILURE: u32 = 31;
const ERROR_FILE_INVALID: u32 = 1006;

pub fn register(t: &mut HostTable) {
    let k = "kernel32";
    t.add(k, "CreateFileA", stdcall!(create_file_a));
    t.add(k, "CreateFileW", stdcall!(create_file_w));
    t.add(k, "ReadFile", stdcall!(read_file));
    t.add(k, "WriteFile", stdcall!(write_file));
    t.add(k, "SetFilePointer", stdcall!(set_file_pointer));
    t.add(k, "SetFilePointerEx", stdcall!(set_file_pointer_ex));
    t.add(k, "GetFileSize", stdcall!(get_file_size));
    t.add(k, "GetFileSizeEx", stdcall!(get_file_size_ex));
    t.add(k, "CloseHandle", stdcall!(close_handle));
    t.add(k, "GetFileType", stdcall!(get_file_type));
    t.add(k, "FlushFileBuffers", stdcall!(flush_file_buffers));
    t.add(k, "SetEndOfFile", stdcall!(set_end_of_file));
    t.add(k, "GetFileInformationByHandle", stdcall!(get_file_information_by_handle));
    t.add(k, "GetFileTime", stdcall!(get_file_time));
    t.add(k, "SetFileTime", stdcall!(set_file_time));
    t.add(k, "LockFile", stdcall!(lock_file));
    t.add(k, "UnlockFile", stdcall!(lock_file));
    t.add(k, "FindFirstFileA", stdcall!(find_first_file_a));
    t.add(k, "FindFirstFileW", stdcall!(find_first_file_w));
    t.add(k, "FindNextFileA", stdcall!(find_next_file_a));
    t.add(k, "FindNextFileW", stdcall!(find_next_file_w));
    t.add(k, "FindClose", stdcall!(find_close));
    t.add(k, "GetFileAttributesA", stdcall!(get_file_attributes_a));
    t.add(k, "GetFileAttributesW", stdcall!(get_file_attributes_w));
    t.add(k, "GetFileAttributesExA", stdcall!(get_file_attributes_ex_a));
    t.add(k, "SetFileAttributesA", stdcall!(set_file_attributes_a));
    t.add(k, "SetFileAttributesW", stdcall!(set_file_attributes_w));
    t.add(k, "GetCurrentDirectoryA", stdcall!(get_current_directory_a));
    t.add(k, "GetCurrentDirectoryW", stdcall!(get_current_directory_w));
    t.add(k, "SetCurrentDirectoryA", stdcall!(set_current_directory_a));
    t.add(k, "SetCurrentDirectoryW", stdcall!(set_current_directory_w));
    t.add(k, "GetFullPathNameA", stdcall!(get_full_path_name_a));
    t.add(k, "GetFullPathNameW", stdcall!(get_full_path_name_w));
    t.add(k, "DeleteFileA", stdcall!(delete_file_a));
    t.add(k, "DeleteFileW", stdcall!(delete_file_w));
    t.add(k, "CreateDirectoryA", stdcall!(create_directory_a));
    t.add(k, "CreateDirectoryW", stdcall!(create_directory_w));
    t.add(k, "RemoveDirectoryA", stdcall!(remove_directory_a));
    t.add(k, "RemoveDirectoryW", stdcall!(remove_directory_w));
    t.add(k, "MoveFileA", stdcall!(move_file_a));
    t.add(k, "MoveFileW", stdcall!(move_file_w));
    t.add(k, "CopyFileA", stdcall!(copy_file_a));
    t.add(k, "GetDriveTypeA", stdcall!(get_drive_type_a));
    t.add(k, "GetDriveTypeW", stdcall!(get_drive_type_w));
    t.add(k, "GetLogicalDrives", stdcall!(get_logical_drives));
    t.add(k, "GetDiskFreeSpaceA", stdcall!(get_disk_free_space_a));
    t.add(k, "GetVolumeInformationA", stdcall!(get_volume_information_a));
    t.add(k, "GetLogicalDriveStringsA", stdcall!(get_logical_drive_strings_a));
    t.add(k, "QueryDosDeviceA", stdcall!(query_dos_device_a));
    t.add(k, "GetStdHandle", stdcall!(get_std_handle));
    t.add(k, "SetStdHandle", stdcall!(set_std_handle));
    t.add(k, "DuplicateHandle", stdcall!(duplicate_handle));
    t.add(k, "GetConsoleMode", stdcall!(get_console_mode));
    t.add(k, "SetConsoleMode", stdcall!(set_console_mode));
    t.add(k, "WriteConsoleA", stdcall!(write_console_a));
    t.add(k, "WriteConsoleW", stdcall!(write_console_w));
    t.add(k, "GetNumberOfConsoleInputEvents", stdcall!(get_number_of_console_input_events));
    t.add(k, "PeekConsoleInputA", stdcall!(peek_console_input_a));
    t.add(k, "CreateFileMappingA", stdcall!(create_file_mapping_a));
    t.add(k, "MapViewOfFile", stdcall!(map_view_of_file));
    t.add(k, "UnmapViewOfFile", stdcall!(unmap_view_of_file));
}

fn io_error(error: &std::io::Error) -> u32 {
    use std::io::ErrorKind::*;
    match error.kind() {
        NotFound => ERROR_FILE_NOT_FOUND,
        PermissionDenied | ReadOnlyFilesystem => ERROR_ACCESS_DENIED,
        AlreadyExists => ERROR_ALREADY_EXISTS,
        DirectoryNotEmpty => ERROR_DIR_NOT_EMPTY,
        NotADirectory => ERROR_PATH_NOT_FOUND,
        _ => ERROR_GEN_FAILURE,
    }
}

fn file_time_of(time: std::io::Result<std::time::SystemTime>) -> u64 {
    match time.ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()) {
        Some(d) => 116_444_736_000_000_000 + d.as_secs() * 10_000_000 + u64::from(d.subsec_nanos()) / 100,
        None => now_file_time(),
    }
}

fn attributes_of(meta: &std::fs::Metadata) -> u32 {
    let mut attrs = if meta.is_dir() { FILE_ATTRIBUTE_DIRECTORY } else { FILE_ATTRIBUTE_ARCHIVE };
    if meta.permissions().readonly() {
        attrs |= FILE_ATTRIBUTE_READONLY;
    }
    attrs
}

fn file_of(ctx: &Ctx, handle: u32) -> Option<Arc<Mutex<FileObject>>> {
    match ctx.process.handles.lock().unwrap().get(handle) {
        Some(Object::File(file)) => Some(file),
        _ => None,
    }
}

fn console_of(ctx: &Ctx, handle: u32) -> Option<StdStream> {
    match ctx.process.handles.lock().unwrap().get(handle) {
        Some(Object::Console(stream)) => Some(stream),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn create_file(ctx: &mut Ctx, name: u32, access: u32, disposition: u32, enc: Enc) -> Result<u32, Fault> {
    let name = enc.read(ctx.mem(), name)?;
    match name.to_ascii_uppercase().as_str() {
        "CONOUT$" | "CON" => return Ok(ctx.process.std_handle(StdStream::Output)),
        "CONIN$" => return Ok(ctx.process.std_handle(StdStream::Input)),
        _ => {}
    }
    if name.starts_with("\\\\") {
        return Ok(ctx.fail(ERROR_PATH_NOT_FOUND, INVALID_HANDLE_VALUE));
    }
    let read = access & (GENERIC_READ | GENERIC_ALL | FILE_READ_DATA) != 0;
    let write = access & (GENERIC_WRITE | GENERIC_ALL | FILE_WRITE_DATA | FILE_APPEND_DATA) != 0;
    let modifies = write || matches!(disposition, CREATE_NEW | CREATE_ALWAYS | TRUNCATE_EXISTING);
    let (existing, target) = {
        let fs = ctx.process.fs.lock().unwrap();
        let existing = fs.resolve_existing(&name);
        let target = match &existing {
            Ok(path) if path.is_dir() => Ok(path.clone()),
            _ if modifies => fs.writable(&name),
            Ok(path) => Ok(path.clone()),
            Err(_) => fs.resolve_for_create(&name),
        };
        (existing, target)
    };
    let target = match (&existing, target) {
        (_, Ok(path)) => path,
        (Err(code), Err(_)) => return Ok(ctx.fail(*code, INVALID_HANDLE_VALUE)),
        (Ok(_), Err(code)) => return Ok(ctx.fail(code, INVALID_HANDLE_VALUE)),
    };
    if target.is_dir() {
        return Ok(ctx.fail(ERROR_ACCESS_DENIED, INVALID_HANDLE_VALUE));
    }
    let exists = existing.is_ok();
    let mut options = OpenOptions::new();
    options.read(read || !write).write(write);
    let mut already = false;
    match disposition {
        CREATE_NEW if exists => return Ok(ctx.fail(ERROR_FILE_EXISTS, INVALID_HANDLE_VALUE)),
        CREATE_NEW => {
            options.write(true).create_new(true);
        }
        CREATE_ALWAYS => {
            options.write(true).create(true).truncate(true);
            already = exists;
        }
        OPEN_EXISTING if !exists => {
            return Ok(ctx.fail(existing.err().unwrap_or(ERROR_FILE_NOT_FOUND), INVALID_HANDLE_VALUE));
        }
        OPEN_EXISTING => {}
        OPEN_ALWAYS => {
            if !exists {
                options.write(true).create(true);
            }
            already = exists;
        }
        TRUNCATE_EXISTING if !exists => {
            return Ok(ctx.fail(existing.err().unwrap_or(ERROR_FILE_NOT_FOUND), INVALID_HANDLE_VALUE));
        }
        TRUNCATE_EXISTING if !write => return Ok(ctx.fail(ERROR_INVALID_PARAMETER, INVALID_HANDLE_VALUE)),
        TRUNCATE_EXISTING => {
            options.truncate(true);
        }
        _ => return Ok(ctx.fail(ERROR_INVALID_PARAMETER, INVALID_HANDLE_VALUE)),
    }
    let file = match options.open(&target) {
        Ok(file) => file,
        Err(error) => return Ok(ctx.fail(io_error(&error), INVALID_HANDLE_VALUE)),
    };
    let guest = ctx.process.fs.lock().unwrap().normalize(&name).unwrap_or(name);
    let object = FileObject { file, host: target, guest, access };
    let handle = ctx.process.handles.lock().unwrap().insert(Object::File(Arc::new(Mutex::new(object))));
    ctx.set_last_error(if already { ERROR_ALREADY_EXISTS } else { 0 });
    Ok(handle)
}

#[allow(clippy::too_many_arguments)]
fn create_file_a(
    ctx: &mut Ctx,
    name: u32,
    access: u32,
    _share: u32,
    _security: u32,
    disposition: u32,
    _flags: u32,
    _template: u32,
) -> Result<u32, Fault> {
    create_file(ctx, name, access, disposition, Enc::A)
}

#[allow(clippy::too_many_arguments)]
fn create_file_w(
    ctx: &mut Ctx,
    name: u32,
    access: u32,
    _share: u32,
    _security: u32,
    disposition: u32,
    _flags: u32,
    _template: u32,
) -> Result<u32, Fault> {
    create_file(ctx, name, access, disposition, Enc::W)
}

fn read_file(ctx: &mut Ctx, handle: u32, buf: u32, len: u32, read: u32, _overlapped: u32) -> Result<bool, Fault> {
    if let Some(stream) = console_of(ctx, handle) {
        put_u32(ctx.mem(), read, 0)?;
        return Ok(stream == StdStream::Input || ctx.fail(ERROR_ACCESS_DENIED, false));
    }
    let Some(file) = file_of(ctx, handle) else { return Ok(ctx.fail(ERROR_INVALID_HANDLE, false)) };
    let mut file = file.lock().unwrap();
    let outcome = ctx.mem().with_slice_mut(buf, len, |slice| {
        let mut done = 0;
        while done < slice.len() {
            match file.file.read(&mut slice[done..]) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(done as u32)
    });
    drop(file);
    match outcome {
        Err(_) => Ok(ctx.fail(ERROR_NOACCESS, false)),
        Ok(Err(error)) => Ok(ctx.fail(io_error(&error), false)),
        Ok(Ok(n)) => {
            put_u32(ctx.mem(), read, n)?;
            Ok(true)
        }
    }
}

fn write_host_stream(stream: StdStream, data: &[u8]) -> bool {
    match stream {
        StdStream::Output => std::io::stdout().write_all(data).and_then(|_| std::io::stdout().flush()).is_ok(),
        StdStream::Error => std::io::stderr().write_all(data).is_ok(),
        StdStream::Input => false,
    }
}

fn write_file(ctx: &mut Ctx, handle: u32, buf: u32, len: u32, written: u32, _overlapped: u32) -> Result<bool, Fault> {
    let Ok(data) = ctx.mem().read_bytes(buf, len) else { return Ok(ctx.fail(ERROR_NOACCESS, false)) };
    if let Some(stream) = console_of(ctx, handle) {
        if !write_host_stream(stream, &data) {
            return Ok(ctx.fail(ERROR_ACCESS_DENIED, false));
        }
        put_u32(ctx.mem(), written, len)?;
        return Ok(true);
    }
    let Some(file) = file_of(ctx, handle) else { return Ok(ctx.fail(ERROR_INVALID_HANDLE, false)) };
    let mut file = file.lock().unwrap();
    if file.guest.to_ascii_lowercase().ends_with(".log") {
        echo_log(&data);
    }
    let result = file.file.write_all(&data);
    drop(file);
    match result {
        Ok(()) => {
            put_u32(ctx.mem(), written, len)?;
            Ok(true)
        }
        Err(error) => Ok(ctx.fail(io_error(&error), false)),
    }
}

/// Mirrors what the game writes to its log files on stdout. UE2 logs are
/// UTF-16 with a byte order mark; others are taken as ANSI.
fn echo_log(data: &[u8]) {
    let wide = data.len() >= 2 && data.len() % 2 == 0 && data.iter().skip(1).step_by(2).filter(|&&b| b == 0).count() * 2 >= data.len() / 2;
    let text = if wide {
        let units: Vec<u16> = data.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).filter(|&u| u != 0xFEFF).collect();
        String::from_utf16_lossy(&units)
    } else {
        crate::win32::text::ansi_to_string(data)
    };
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.replace("\r\n", "\n").as_bytes());
    let _ = out.flush();
}

fn seek(ctx: &mut Ctx, handle: u32, distance: i64, method: u32) -> Option<u64> {
    let Some(file) = file_of(ctx, handle) else { return ctx.fail(ERROR_INVALID_HANDLE, None) };
    let mut file = file.lock().unwrap();
    let base = match method {
        0 => 0,
        1 => file.file.stream_position().ok()? as i64,
        2 => file.file.metadata().ok()?.len() as i64,
        _ => {
            drop(file);
            return ctx.fail(ERROR_INVALID_PARAMETER, None);
        }
    };
    let target = base + distance;
    if target < 0 {
        drop(file);
        return ctx.fail(ERROR_NEGATIVE_SEEK, None);
    }
    file.file.seek(SeekFrom::Start(target as u64)).ok()
}

fn set_file_pointer(ctx: &mut Ctx, handle: u32, low: i32, high: u32, method: u32) -> Result<u32, Fault> {
    let distance = if high != 0 {
        i64::from(ctx.mem().read_u32(high)? as i32) << 32 | i64::from(low as u32)
    } else {
        i64::from(low)
    };
    match seek(ctx, handle, distance, method) {
        Some(position) => {
            put_u32(ctx.mem(), high, (position >> 32) as u32)?;
            ctx.set_last_error(0);
            Ok(position as u32)
        }
        None => Ok(INVALID_SET_FILE_POINTER),
    }
}

fn set_file_pointer_ex(ctx: &mut Ctx, handle: u32, distance: i64, new_position: u32, method: u32) -> Result<bool, Fault> {
    match seek(ctx, handle, distance, method) {
        Some(position) => {
            if new_position != 0 {
                ctx.mem().write_u64(new_position, position)?;
            }
            Ok(true)
        }
        None => Ok(false),
    }
}

fn file_size(ctx: &mut Ctx, handle: u32) -> Option<u64> {
    let Some(file) = file_of(ctx, handle) else { return ctx.fail(ERROR_INVALID_HANDLE, None) };
    let size = file.lock().unwrap().file.metadata().map(|m| m.len());
    size.ok()
}

fn get_file_size(ctx: &mut Ctx, handle: u32, high: u32) -> Result<u32, Fault> {
    match file_size(ctx, handle) {
        Some(size) => {
            put_u32(ctx.mem(), high, (size >> 32) as u32)?;
            ctx.set_last_error(0);
            Ok(size as u32)
        }
        None => Ok(u32::MAX),
    }
}

fn get_file_size_ex(ctx: &mut Ctx, handle: u32, out: u32) -> Result<bool, Fault> {
    match file_size(ctx, handle) {
        Some(size) => {
            ctx.mem().write_u64(out, size)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

fn close_handle(ctx: &mut Ctx, handle: u32) -> bool {
    if handle == CURRENT_PROCESS || handle == CURRENT_THREAD {
        return true;
    }
    ctx.process.handles.lock().unwrap().remove(handle).is_some() || ctx.fail(ERROR_INVALID_HANDLE, false)
}

fn get_file_type(ctx: &mut Ctx, handle: u32) -> u32 {
    match ctx.process.handles.lock().unwrap().get(handle) {
        Some(Object::File(_)) => FILE_TYPE_DISK,
        Some(Object::Console(_)) => FILE_TYPE_CHAR,
        Some(_) => FILE_TYPE_UNKNOWN,
        None => {
            ctx.set_last_error(ERROR_INVALID_HANDLE);
            FILE_TYPE_UNKNOWN
        }
    }
}

fn flush_file_buffers(ctx: &mut Ctx, handle: u32) -> bool {
    if console_of(ctx, handle).is_some() {
        return true;
    }
    match file_of(ctx, handle) {
        Some(file) => file.lock().unwrap().file.flush().is_ok(),
        None => ctx.fail(ERROR_INVALID_HANDLE, false),
    }
}

fn set_end_of_file(ctx: &mut Ctx, handle: u32) -> bool {
    let Some(file) = file_of(ctx, handle) else { return ctx.fail(ERROR_INVALID_HANDLE, false) };
    let mut file = file.lock().unwrap();
    let result = file.file.stream_position().and_then(|pos| file.file.set_len(pos));
    drop(file);
    match result {
        Ok(()) => true,
        Err(error) => ctx.fail(io_error(&error), false),
    }
}

fn metadata_of(ctx: &mut Ctx, handle: u32) -> Option<std::fs::Metadata> {
    let Some(file) = file_of(ctx, handle) else { return ctx.fail(ERROR_INVALID_HANDLE, None) };
    let meta = file.lock().unwrap().file.metadata();
    meta.ok()
}

/// Fills a `BY_HANDLE_FILE_INFORMATION` (52 bytes).
fn get_file_information_by_handle(ctx: &mut Ctx, handle: u32, info: u32) -> Result<bool, Fault> {
    let Some(meta) = metadata_of(ctx, handle) else { return Ok(false) };
    let created = file_time_of(meta.created());
    let accessed = file_time_of(meta.accessed());
    let modified = file_time_of(meta.modified());
    let size = meta.len();
    use std::os::unix::fs::MetadataExt;
    let ino = meta.ino();
    write_u32s(
        ctx.mem(),
        info,
        &[
            attributes_of(&meta),
            created as u32,
            (created >> 32) as u32,
            accessed as u32,
            (accessed >> 32) as u32,
            modified as u32,
            (modified >> 32) as u32,
            meta.dev() as u32,
            (size >> 32) as u32,
            size as u32,
            meta.nlink() as u32,
            (ino >> 32) as u32,
            ino as u32,
        ],
    )?;
    Ok(true)
}

fn get_file_time(ctx: &mut Ctx, handle: u32, created: u32, accessed: u32, written: u32) -> Result<bool, Fault> {
    let Some(meta) = metadata_of(ctx, handle) else { return Ok(false) };
    for (ptr, time) in [(created, meta.created()), (accessed, meta.accessed()), (written, meta.modified())] {
        if ptr != 0 {
            ctx.mem().write_u64(ptr, file_time_of(time))?;
        }
    }
    Ok(true)
}

fn set_file_time(ctx: &mut Ctx, handle: u32, _created: u32, accessed: u32, written: u32) -> Result<bool, Fault> {
    let Some(file) = file_of(ctx, handle) else { return Ok(ctx.fail(ERROR_INVALID_HANDLE, false)) };
    let to_host = |ft: u64| UNIX_EPOCH + std::time::Duration::from_nanos(ft.saturating_sub(116_444_736_000_000_000) * 100);
    let mut times = std::fs::FileTimes::new();
    if accessed != 0 {
        times = times.set_accessed(to_host(ctx.mem().read_u64(accessed)?));
    }
    if written != 0 {
        times = times.set_modified(to_host(ctx.mem().read_u64(written)?));
    }
    let result = file.lock().unwrap().file.set_times(times);
    Ok(result.is_ok() || ctx.fail(ERROR_ACCESS_DENIED, false))
}

/// Byte-range locks only matter between processes; there is one.
fn lock_file(ctx: &mut Ctx, handle: u32, _off_low: u32, _off_high: u32, _len_low: u32, _len_high: u32) -> bool {
    file_of(ctx, handle).is_some() || ctx.fail(ERROR_INVALID_HANDLE, false)
}

/// Writes a `WIN32_FIND_DATAA` (320 bytes) or `WIN32_FIND_DATAW` (592).
fn write_find_data(ctx: &Ctx, out: u32, entry: &DirEntry, enc: Enc) -> Result<(), Fault> {
    let size = if enc == Enc::A { 320 } else { 592 };
    let meta = entry.host.as_deref().and_then(|p| std::fs::metadata(p).ok());
    let (attrs, created, accessed, modified, len) = match &meta {
        Some(m) => (
            attributes_of(m),
            file_time_of(m.created()),
            file_time_of(m.accessed()),
            file_time_of(m.modified()),
            if m.is_dir() { 0 } else { m.len() },
        ),
        None => (FILE_ATTRIBUTE_DIRECTORY, now_file_time(), now_file_time(), now_file_time(), 0),
    };
    let attrs = if entry.is_dir { attrs | FILE_ATTRIBUTE_DIRECTORY } else { attrs };
    let mem = ctx.mem();
    mem.fill(out, size, 0)?;
    write_u32s(
        mem,
        out,
        &[
            attrs,
            created as u32,
            (created >> 32) as u32,
            accessed as u32,
            (accessed >> 32) as u32,
            modified as u32,
            (modified >> 32) as u32,
            (len >> 32) as u32,
            len as u32,
        ],
    )?;
    let name: String = entry.name.chars().take(259).collect();
    enc.write(mem, out + 44, &name)
}

fn find_first_file(ctx: &mut Ctx, pattern: u32, data: u32, enc: Enc) -> Result<u32, Fault> {
    let pattern = enc.read(ctx.mem(), pattern)?;
    let found = ctx.process.fs.lock().unwrap().find(&pattern);
    let entries = match found {
        Ok(entries) => entries,
        Err(code) => return Ok(ctx.fail(code, INVALID_HANDLE_VALUE)),
    };
    write_find_data(ctx, data, &entries[0], enc)?;
    let state = FindState { entries, next: 1 };
    Ok(ctx.process.handles.lock().unwrap().insert(Object::Find(Arc::new(Mutex::new(state)))))
}

fn find_first_file_a(ctx: &mut Ctx, pattern: u32, data: u32) -> Result<u32, Fault> {
    find_first_file(ctx, pattern, data, Enc::A)
}

fn find_first_file_w(ctx: &mut Ctx, pattern: u32, data: u32) -> Result<u32, Fault> {
    find_first_file(ctx, pattern, data, Enc::W)
}

fn find_next_file(ctx: &mut Ctx, handle: u32, data: u32, enc: Enc) -> Result<bool, Fault> {
    let state = match ctx.process.handles.lock().unwrap().get(handle) {
        Some(Object::Find(state)) => state,
        _ => return Ok(ctx.fail(ERROR_INVALID_HANDLE, false)),
    };
    let mut state = state.lock().unwrap();
    let Some(entry) = state.entries.get(state.next).cloned() else {
        drop(state);
        return Ok(ctx.fail(ERROR_NO_MORE_FILES, false));
    };
    state.next += 1;
    drop(state);
    write_find_data(ctx, data, &entry, enc)?;
    Ok(true)
}

fn find_next_file_a(ctx: &mut Ctx, handle: u32, data: u32) -> Result<bool, Fault> {
    find_next_file(ctx, handle, data, Enc::A)
}

fn find_next_file_w(ctx: &mut Ctx, handle: u32, data: u32) -> Result<bool, Fault> {
    find_next_file(ctx, handle, data, Enc::W)
}

fn find_close(ctx: &mut Ctx, handle: u32) -> bool {
    let mut handles = ctx.process.handles.lock().unwrap();
    match handles.get(handle) {
        Some(Object::Find(_)) => handles.remove(handle).is_some(),
        _ => {
            drop(handles);
            ctx.fail(ERROR_INVALID_HANDLE, false)
        }
    }
}

fn path_metadata(ctx: &mut Ctx, name: &str) -> Option<std::fs::Metadata> {
    let resolved = ctx.process.fs.lock().unwrap().resolve_existing(name);
    match resolved {
        Ok(path) => std::fs::metadata(path).ok(),
        Err(code) => ctx.fail(code, None),
    }
}

fn get_file_attributes(ctx: &mut Ctx, name: u32, enc: Enc) -> Result<u32, Fault> {
    let name = enc.read(ctx.mem(), name)?;
    Ok(path_metadata(ctx, &name).map_or(INVALID_FILE_ATTRIBUTES, |m| attributes_of(&m)))
}

fn get_file_attributes_a(ctx: &mut Ctx, name: u32) -> Result<u32, Fault> {
    get_file_attributes(ctx, name, Enc::A)
}

fn get_file_attributes_w(ctx: &mut Ctx, name: u32) -> Result<u32, Fault> {
    get_file_attributes(ctx, name, Enc::W)
}

/// Fills a `WIN32_FILE_ATTRIBUTE_DATA` (36 bytes).
fn get_file_attributes_ex_a(ctx: &mut Ctx, name: u32, level: u32, out: u32) -> Result<bool, Fault> {
    if level != 0 {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, false));
    }
    let name = Enc::A.read(ctx.mem(), name)?;
    let Some(meta) = path_metadata(ctx, &name) else { return Ok(false) };
    let (c, a, w) = (file_time_of(meta.created()), file_time_of(meta.accessed()), file_time_of(meta.modified()));
    let len = if meta.is_dir() { 0 } else { meta.len() };
    write_u32s(
        ctx.mem(),
        out,
        &[attributes_of(&meta), c as u32, (c >> 32) as u32, a as u32, (a >> 32) as u32, w as u32, (w >> 32) as u32, (len >> 32) as u32, len as u32],
    )?;
    Ok(true)
}

fn set_file_attributes(ctx: &mut Ctx, name: u32, attrs: u32, enc: Enc) -> Result<bool, Fault> {
    let name = enc.read(ctx.mem(), name)?;
    let resolved = {
        let fs = ctx.process.fs.lock().unwrap();
        fs.resolve_existing(&name).and_then(|p| if p.is_dir() || !fs.is_protected(&p) { Ok(p) } else { fs.writable(&name) })
    };
    let path = match resolved {
        Ok(path) => path,
        Err(code) => return Ok(ctx.fail(code, false)),
    };
    if ctx.process.fs.lock().unwrap().is_protected(&path) {
        return Ok(true);
    }
    let Ok(meta) = std::fs::metadata(&path) else { return Ok(ctx.fail(ERROR_FILE_NOT_FOUND, false)) };
    let mut permissions = meta.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(attrs & FILE_ATTRIBUTE_READONLY != 0);
    Ok(std::fs::set_permissions(&path, permissions).is_ok() || ctx.fail(ERROR_ACCESS_DENIED, false))
}

fn set_file_attributes_a(ctx: &mut Ctx, name: u32, attrs: u32) -> Result<bool, Fault> {
    set_file_attributes(ctx, name, attrs, Enc::A)
}

fn set_file_attributes_w(ctx: &mut Ctx, name: u32, attrs: u32) -> Result<bool, Fault> {
    set_file_attributes(ctx, name, attrs, Enc::W)
}

fn get_current_directory(ctx: &mut Ctx, size: u32, buf: u32, enc: Enc) -> Result<u32, Fault> {
    let cwd = ctx.process.fs.lock().unwrap().cwd().to_string();
    copy_out(ctx.mem(), enc, buf, size, &cwd)
}

fn get_current_directory_a(ctx: &mut Ctx, size: u32, buf: u32) -> Result<u32, Fault> {
    get_current_directory(ctx, size, buf, Enc::A)
}

fn get_current_directory_w(ctx: &mut Ctx, size: u32, buf: u32) -> Result<u32, Fault> {
    get_current_directory(ctx, size, buf, Enc::W)
}

fn set_current_directory(ctx: &mut Ctx, path: u32, enc: Enc) -> Result<bool, Fault> {
    let path = enc.read(ctx.mem(), path)?;
    let result = ctx.process.fs.lock().unwrap().set_cwd(&path);
    Ok(match result {
        Ok(()) => true,
        Err(code) => ctx.fail(code, false),
    })
}

fn set_current_directory_a(ctx: &mut Ctx, path: u32) -> Result<bool, Fault> {
    set_current_directory(ctx, path, Enc::A)
}

fn set_current_directory_w(ctx: &mut Ctx, path: u32) -> Result<bool, Fault> {
    set_current_directory(ctx, path, Enc::W)
}

fn get_full_path_name(ctx: &mut Ctx, name: u32, size: u32, buf: u32, file_part: u32, enc: Enc) -> Result<u32, Fault> {
    let name = enc.read(ctx.mem(), name)?;
    let normalized = ctx.process.fs.lock().unwrap().normalize(&name);
    let full = match normalized {
        Ok(full) => full,
        Err(code) => return Ok(ctx.fail(code, 0)),
    };
    let written = copy_out(ctx.mem(), enc, buf, size, &full)?;
    if written < size && file_part != 0 {
        let part = match full.rfind('\\') {
            Some(i) if i + 1 < full.len() => buf + enc.len(&full[..=i]) * enc.unit(),
            _ => 0,
        };
        ctx.mem().write_u32(file_part, part)?;
    }
    Ok(written)
}

fn get_full_path_name_a(ctx: &mut Ctx, name: u32, size: u32, buf: u32, file_part: u32) -> Result<u32, Fault> {
    get_full_path_name(ctx, name, size, buf, file_part, Enc::A)
}

fn get_full_path_name_w(ctx: &mut Ctx, name: u32, size: u32, buf: u32, file_part: u32) -> Result<u32, Fault> {
    get_full_path_name(ctx, name, size, buf, file_part, Enc::W)
}

/// Runs `op` on the existing host path named by a guest string argument.
fn with_existing(ctx: &mut Ctx, name: u32, enc: Enc, op: impl FnOnce(&Path) -> std::io::Result<()>) -> Result<bool, Fault> {
    let name = enc.read(ctx.mem(), name)?;
    let resolved = {
        let fs = ctx.process.fs.lock().unwrap();
        fs.resolve_existing(&name).and_then(|p| if fs.is_protected(&p) { Err(ERROR_ACCESS_DENIED) } else { Ok(p) })
    };
    Ok(match resolved {
        Ok(path) => match op(&path) {
            Ok(()) => true,
            Err(error) => ctx.fail(io_error(&error), false),
        },
        Err(code) => ctx.fail(code, false),
    })
}

fn delete_file_a(ctx: &mut Ctx, name: u32) -> Result<bool, Fault> {
    with_existing(ctx, name, Enc::A, |p| if p.is_dir() { Err(std::io::ErrorKind::PermissionDenied.into()) } else { std::fs::remove_file(p) })
}

fn delete_file_w(ctx: &mut Ctx, name: u32) -> Result<bool, Fault> {
    with_existing(ctx, name, Enc::W, |p| if p.is_dir() { Err(std::io::ErrorKind::PermissionDenied.into()) } else { std::fs::remove_file(p) })
}

fn remove_directory_a(ctx: &mut Ctx, name: u32) -> Result<bool, Fault> {
    with_existing(ctx, name, Enc::A, |p| std::fs::remove_dir(p))
}

fn remove_directory_w(ctx: &mut Ctx, name: u32) -> Result<bool, Fault> {
    with_existing(ctx, name, Enc::W, |p| std::fs::remove_dir(p))
}

fn create_directory(ctx: &mut Ctx, name: u32, enc: Enc) -> Result<bool, Fault> {
    let name = enc.read(ctx.mem(), name)?;
    let (existing, target) = {
        let fs = ctx.process.fs.lock().unwrap();
        (fs.resolve_existing(&name), fs.resolve_for_create(&name))
    };
    if existing.is_ok() {
        return Ok(ctx.fail(ERROR_ALREADY_EXISTS, false));
    }
    Ok(match target {
        Ok(path) => match std::fs::create_dir(path) {
            Ok(()) => true,
            Err(error) => ctx.fail(io_error(&error), false),
        },
        Err(code) => ctx.fail(code, false),
    })
}

fn create_directory_a(ctx: &mut Ctx, name: u32, _security: u32) -> Result<bool, Fault> {
    create_directory(ctx, name, Enc::A)
}

fn create_directory_w(ctx: &mut Ctx, name: u32, _security: u32) -> Result<bool, Fault> {
    create_directory(ctx, name, Enc::W)
}

fn transfer(ctx: &mut Ctx, src: u32, dst: u32, enc: Enc, overwrite: bool, copy: bool) -> Result<bool, Fault> {
    let src = enc.read(ctx.mem(), src)?;
    let dst = enc.read(ctx.mem(), dst)?;
    let (from, to_existing, to) = {
        let fs = ctx.process.fs.lock().unwrap();
        (fs.resolve_existing(&src), fs.resolve_existing(&dst), fs.resolve_for_create(&dst))
    };
    let from = match from {
        Ok(path) => path,
        Err(code) => return Ok(ctx.fail(code, false)),
    };
    if to_existing.is_ok() && !overwrite {
        return Ok(ctx.fail(if copy { ERROR_FILE_EXISTS } else { ERROR_ALREADY_EXISTS }, false));
    }
    let to = match to {
        Ok(path) => path,
        Err(code) => return Ok(ctx.fail(code, false)),
    };
    // A protected game file is copied: the game directory is not changed.
    let protected = ctx.process.fs.lock().unwrap().is_protected(&from);
    let result = if copy || protected {
        std::fs::copy(&from, &to).map(|_| ())
    } else {
        std::fs::rename(&from, &to)
    };
    Ok(match result {
        Ok(()) => true,
        Err(error) => ctx.fail(io_error(&error), false),
    })
}

fn move_file_a(ctx: &mut Ctx, src: u32, dst: u32) -> Result<bool, Fault> {
    transfer(ctx, src, dst, Enc::A, false, false)
}

fn move_file_w(ctx: &mut Ctx, src: u32, dst: u32) -> Result<bool, Fault> {
    transfer(ctx, src, dst, Enc::W, false, false)
}

fn copy_file_a(ctx: &mut Ctx, src: u32, dst: u32, fail_if_exists: bool) -> Result<bool, Fault> {
    transfer(ctx, src, dst, Enc::A, !fail_if_exists, true)
}

fn drive_type(ctx: &mut Ctx, root: Option<String>) -> u32 {
    let root = root.unwrap_or_else(|| ctx.process.fs.lock().unwrap().cwd().to_string());
    if ctx.process.cdrom.as_ref().is_some_and(|cd| cd.is_root(&root)) {
        return DRIVE_CDROM;
    }
    let drive = root.get(..2).map(str::to_ascii_uppercase);
    if drive.as_deref() == Some("C:") && root.len() <= 3 { DRIVE_FIXED } else { DRIVE_NO_ROOT_DIR }
}

/// Drive letters that exist: `C:` and the CD-ROM drive.
fn drive_letters(ctx: &Ctx) -> Vec<char> {
    let mut letters = vec!['C'];
    letters.extend(ctx.process.cdrom.as_ref().map(|cd| cd.letter));
    letters
}

fn get_logical_drive_strings_a(ctx: &mut Ctx, size: u32, buf: u32) -> Result<u32, Fault> {
    let mut text: Vec<u8> = Vec::new();
    for letter in drive_letters(ctx) {
        text.extend_from_slice(format!("{letter}:\\").as_bytes());
        text.push(0);
    }
    let len = text.len() as u32;
    if len + 1 > size || buf == 0 {
        return Ok(len + 1);
    }
    text.push(0);
    ctx.mem().write_bytes(buf, &text)?;
    Ok(len)
}

/// `QueryDosDevice` for a drive: the NT device behind it.
fn query_dos_device_a(ctx: &mut Ctx, name: u32, buf: u32, size: u32) -> Result<u32, Fault> {
    let name = Enc::A.read_opt(ctx.mem(), name)?;
    let Some(name) = name else {
        // Every DOS device name; the drives are the ones programs look for.
        let mut list: Vec<u8> = Vec::new();
        for letter in drive_letters(ctx) {
            list.extend_from_slice(format!("{letter}:").as_bytes());
            list.push(0);
        }
        list.push(0);
        if list.len() as u32 > size {
            return Ok(ctx.fail(super::ERROR_INSUFFICIENT_BUFFER, 0));
        }
        ctx.mem().write_bytes(buf, &list)?;
        return Ok(list.len() as u32);
    };
    let target = match name.to_ascii_uppercase().as_str() {
        "C:" => "\\Device\\HarddiskVolume1".to_string(),
        n if ctx.process.cdrom.as_ref().is_some_and(|cd| cd.is_root(n)) => "\\Device\\CdRom0".to_string(),
        _ => return Ok(ctx.fail(super::ERROR_FILE_NOT_FOUND, 0)),
    };
    let mut bytes = target.into_bytes();
    bytes.extend_from_slice(&[0, 0]);
    if bytes.len() as u32 > size {
        return Ok(ctx.fail(super::ERROR_INSUFFICIENT_BUFFER, 0));
    }
    ctx.mem().write_bytes(buf, &bytes)?;
    Ok(bytes.len() as u32)
}

fn get_drive_type_a(ctx: &mut Ctx, root: u32) -> Result<u32, Fault> {
    let root = Enc::A.read_opt(ctx.mem(), root)?;
    Ok(drive_type(ctx, root))
}

fn get_drive_type_w(ctx: &mut Ctx, root: u32) -> Result<u32, Fault> {
    let root = Enc::W.read_opt(ctx.mem(), root)?;
    Ok(drive_type(ctx, root))
}

fn get_logical_drives(ctx: &mut Ctx) -> u32 {
    drive_letters(ctx).iter().fold(0, |mask, &l| mask | 1 << (l as u32 - 'A' as u32))
}

/// Reports 1 GiB free of 2 GiB, small enough for 32-bit arithmetic.
fn get_disk_free_space_a(ctx: &mut Ctx, root: u32, sectors: u32, bytes: u32, free: u32, total: u32) -> Result<bool, Fault> {
    let root = Enc::A.read_opt(ctx.mem(), root)?;
    if drive_type(ctx, root) != DRIVE_FIXED {
        return Ok(ctx.fail(ERROR_PATH_NOT_FOUND, false));
    }
    for (ptr, value) in [(sectors, 8), (bytes, 512), (free, 0x4_0000), (total, 0x8_0000)] {
        put_u32(ctx.mem(), ptr, value)?;
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn get_volume_information_a(
    ctx: &mut Ctx,
    root: u32,
    name: u32,
    name_size: u32,
    serial: u32,
    max_component: u32,
    flags: u32,
    fs_name: u32,
    fs_name_size: u32,
) -> Result<bool, Fault> {
    let root = Enc::A.read_opt(ctx.mem(), root)?;
    let (label, fs, serial_number, component, fs_flags) = match drive_type(ctx, root) {
        DRIVE_FIXED => ("XIII".to_string(), "NTFS", 0x1234_ABCD, 255, 0x6),
        DRIVE_CDROM => {
            let cd = ctx.process.cdrom.as_ref().expect("CD-ROM drive");
            // CDFS on a Joliet disc: case-preserving Unicode names on a
            // read-only volume.
            (cd.disc.volume.clone(), "CDFS", cd.disc.serial, 110, 0x0008_0006)
        }
        _ => return Ok(ctx.fail(ERROR_PATH_NOT_FOUND, false)),
    };
    let (serial_out, component_out, flags_out) = (serial, max_component, flags);
    for (buf, size, text) in [(name, name_size, label.as_str()), (fs_name, fs_name_size, fs)] {
        if buf != 0 {
            if size <= Enc::A.len(text) {
                return Ok(ctx.fail(super::ERROR_INSUFFICIENT_BUFFER, false));
            }
            Enc::A.write(ctx.mem(), buf, text)?;
        }
    }
    put_u32(ctx.mem(), serial_out, serial_number)?;
    put_u32(ctx.mem(), component_out, component)?;
    put_u32(ctx.mem(), flags_out, fs_flags)?;
    Ok(true)
}

fn get_std_handle(ctx: &mut Ctx, which: u32) -> u32 {
    match which {
        STD_INPUT_HANDLE => ctx.process.std_handle(StdStream::Input),
        STD_OUTPUT_HANDLE => ctx.process.std_handle(StdStream::Output),
        STD_ERROR_HANDLE => ctx.process.std_handle(StdStream::Error),
        _ => ctx.fail(ERROR_INVALID_HANDLE, INVALID_HANDLE_VALUE),
    }
}

fn set_std_handle(ctx: &mut Ctx, which: u32, handle: u32) -> bool {
    let index = match which {
        STD_INPUT_HANDLE => 0,
        STD_OUTPUT_HANDLE => 1,
        STD_ERROR_HANDLE => 2,
        _ => return ctx.fail(ERROR_INVALID_HANDLE, false),
    };
    ctx.process.std_handles.lock().unwrap()[index] = handle;
    true
}

#[allow(clippy::too_many_arguments)]
fn duplicate_handle(
    ctx: &mut Ctx,
    source_process: u32,
    source: u32,
    target_process: u32,
    target: u32,
    _access: u32,
    _inherit: u32,
    options: u32,
) -> Result<bool, Fault> {
    if source_process != CURRENT_PROCESS || target_process != CURRENT_PROCESS {
        return Ok(ctx.fail(ERROR_INVALID_HANDLE, false));
    }
    let object = if source == CURRENT_THREAD {
        let id = ctx.thread_id();
        ctx.process.threads.lock().unwrap().objects.get(&id).cloned().map(Object::Waitable)
    } else if source == CURRENT_PROCESS {
        Some(Object::Process)
    } else {
        ctx.process.handles.lock().unwrap().get(source)
    };
    let Some(object) = object else { return Ok(ctx.fail(ERROR_INVALID_HANDLE, false)) };
    let mut handles = ctx.process.handles.lock().unwrap();
    let duplicate = handles.insert(object);
    if options & DUPLICATE_CLOSE_SOURCE != 0 {
        handles.remove(source);
    }
    drop(handles);
    put_u32(ctx.mem(), target, duplicate)?;
    Ok(true)
}

fn get_console_mode(ctx: &mut Ctx, handle: u32, mode: u32) -> Result<bool, Fault> {
    match console_of(ctx, handle) {
        Some(StdStream::Input) => ctx.mem().write_u32(mode, 0x7).map(|_| true),
        Some(_) => ctx.mem().write_u32(mode, 0x3).map(|_| true),
        None => Ok(ctx.fail(ERROR_INVALID_HANDLE, false)),
    }
}

fn set_console_mode(ctx: &mut Ctx, handle: u32, _mode: u32) -> bool {
    console_of(ctx, handle).is_some() || ctx.fail(ERROR_INVALID_HANDLE, false)
}

fn write_console(ctx: &mut Ctx, handle: u32, buf: u32, chars: u32, written: u32, enc: Enc) -> Result<bool, Fault> {
    let Some(stream) = console_of(ctx, handle) else { return Ok(ctx.fail(ERROR_INVALID_HANDLE, false)) };
    let raw = ctx.mem().read_bytes(buf, chars * enc.unit())?;
    let text = match enc {
        Enc::A => crate::win32::text::ansi_to_string(&raw),
        Enc::W => String::from_utf16_lossy(&raw.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()),
    };
    write_host_stream(stream, text.as_bytes());
    put_u32(ctx.mem(), written, chars)?;
    Ok(true)
}

fn write_console_a(ctx: &mut Ctx, handle: u32, buf: u32, chars: u32, written: u32, _reserved: u32) -> Result<bool, Fault> {
    write_console(ctx, handle, buf, chars, written, Enc::A)
}

fn write_console_w(ctx: &mut Ctx, handle: u32, buf: u32, chars: u32, written: u32, _reserved: u32) -> Result<bool, Fault> {
    write_console(ctx, handle, buf, chars, written, Enc::W)
}

/// The console never has pending input.
fn get_number_of_console_input_events(ctx: &mut Ctx, handle: u32, count: u32) -> Result<bool, Fault> {
    if console_of(ctx, handle) != Some(StdStream::Input) {
        return Ok(ctx.fail(ERROR_INVALID_HANDLE, false));
    }
    ctx.mem().write_u32(count, 0)?;
    Ok(true)
}

fn peek_console_input_a(ctx: &mut Ctx, handle: u32, _buf: u32, _len: u32, read: u32) -> Result<bool, Fault> {
    get_number_of_console_input_events(ctx, handle, read)
}

#[allow(clippy::too_many_arguments)]
fn create_file_mapping_a(
    ctx: &mut Ctx,
    file: u32,
    _security: u32,
    protect: u32,
    size_high: u32,
    size_low: u32,
    _name: u32,
) -> u32 {
    let requested = u64::from(size_high) << 32 | u64::from(size_low);
    let (file, size) = if file == INVALID_HANDLE_VALUE {
        if requested == 0 {
            return ctx.fail(ERROR_INVALID_PARAMETER, 0);
        }
        (None, requested)
    } else {
        let Some(object) = file_of(ctx, file) else { return ctx.fail(ERROR_INVALID_HANDLE, 0) };
        let len = object.lock().unwrap().file.metadata().map(|m| m.len()).unwrap_or(0);
        let size = if requested == 0 { len } else { requested };
        if size == 0 {
            return ctx.fail(ERROR_FILE_INVALID, 0);
        }
        (Some(object), size)
    };
    let mapping = Mapping { file, size, protect };
    ctx.process.handles.lock().unwrap().insert(Object::Mapping(Arc::new(mapping)))
}

fn map_view_of_file(ctx: &mut Ctx, mapping: u32, _access: u32, offset_high: u32, offset_low: u32, len: u32) -> Result<u32, Fault> {
    let mapping = match ctx.process.handles.lock().unwrap().get(mapping) {
        Some(Object::Mapping(m)) => m,
        _ => return Ok(ctx.fail(ERROR_INVALID_HANDLE, 0)),
    };
    let offset = u64::from(offset_high) << 32 | u64::from(offset_low);
    if offset > mapping.size || offset % 0x1_0000 != 0 {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, 0));
    }
    let len = if len == 0 { mapping.size - offset } else { u64::from(len) };
    if len == 0 || len > u64::from(u32::MAX) || offset + len > mapping.size {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, 0));
    }
    let Ok(view) = ctx.mem().alloc_kind(0, len as u32, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE, MEM_MAPPED) else {
        return Ok(ctx.fail(ERROR_NOT_ENOUGH_MEMORY, 0));
    };
    if let Some(file) = &mapping.file {
        let mut file = file.lock().unwrap();
        let mut data = Vec::new();
        let saved = file.file.stream_position().unwrap_or(0);
        let result = file
            .file
            .seek(SeekFrom::Start(offset))
            .and_then(|_| (&mut file.file).take(len).read_to_end(&mut data));
        let _ = file.file.seek(SeekFrom::Start(saved));
        drop(file);
        if let Err(error) = result {
            let _ = ctx.mem().free(view, 0, MEM_RELEASE);
            return Ok(ctx.fail(io_error(&error), 0));
        }
        ctx.mem().write_bytes(view, &data)?;
    }
    Ok(view)
}

fn unmap_view_of_file(ctx: &mut Ctx, view: u32) -> bool {
    let region = ctx.mem().query(view);
    if region.kind != MEM_MAPPED || region.allocation_base != view {
        return ctx.fail(ERROR_INVALID_PARAMETER, false);
    }
    ctx.mem().free(view, 0, MEM_RELEASE).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_host(path: &Path) -> Vec<u8> {
        std::fs::read(path).unwrap()
    }
    use crate::win32::testing::TestEnv;

    fn env_with_files() -> TestEnv {
        let env = TestEnv::new();
        let root = env.dir.path();
        std::fs::create_dir_all(root.join("Maps")).unwrap();
        std::fs::write(root.join("System/Default.ini"), b"[Engine]\r\nKey=Value\r\n").unwrap();
        std::fs::write(root.join("Maps/Level01.unr"), vec![7u8; 5000]).unwrap();
        env
    }

    #[test]
    fn create_read_seek() {
        let mut env = env_with_files();
        let name = env.cstr("DEFAULT.INI");
        let h = env.call("kernel32", "CreateFileA", &[name, GENERIC_READ, 1, 0, OPEN_EXISTING, 0x80, 0]);
        assert_ne!(h, INVALID_HANDLE_VALUE);
        assert_eq!(env.last_error(), 0);
        assert_eq!(env.call("kernel32", "GetFileType", &[h]), FILE_TYPE_DISK);
        let high = env.alloc(4);
        env.mem().write_u32(high, 0xdead).unwrap();
        assert_eq!(env.call("kernel32", "GetFileSize", &[h, high]), 21);
        assert_eq!(env.u32_at(high), 0);
        let buf = env.alloc(64);
        let read = env.alloc(4);
        assert_eq!(env.call("kernel32", "ReadFile", &[h, buf, 8, read, 0]), 1);
        assert_eq!(env.u32_at(read), 8);
        assert_eq!(env.mem().read_bytes(buf, 8).unwrap(), b"[Engine]");
        assert_eq!(env.call("kernel32", "SetFilePointer", &[h, -3i32 as u32, 0, 2]), 18);
        assert_eq!(env.call("kernel32", "ReadFile", &[h, buf, 64, read, 0]), 1);
        assert_eq!(env.u32_at(read), 3);
        assert_eq!(env.call("kernel32", "ReadFile", &[h, buf, 64, read, 0]), 1);
        assert_eq!(env.u32_at(read), 0, "end of file reads zero bytes");
        assert_eq!(env.call("kernel32", "SetFilePointer", &[h, -100i32 as u32, 0, 1]), INVALID_SET_FILE_POINTER);
        assert_eq!(env.last_error(), ERROR_NEGATIVE_SEEK);
        let info = env.alloc(52);
        assert_eq!(env.call("kernel32", "GetFileInformationByHandle", &[h, info]), 1);
        assert_eq!(env.u32_at(info + 36), 21);
        assert_eq!(env.call("kernel32", "ReadFile", &[h, 0x10, 4, read, 0]), 0);
        assert_eq!(env.last_error(), ERROR_NOACCESS);
        assert_eq!(env.call("kernel32", "CloseHandle", &[h]), 1);
        assert_eq!(env.call("kernel32", "CloseHandle", &[h]), 0);
        assert_eq!(env.last_error(), ERROR_INVALID_HANDLE);
    }

    #[test]
    fn create_dispositions_and_write() {
        let mut env = env_with_files();
        let name = env.cstr("..\\maps\\Save.sav");
        let missing = env.call("kernel32", "CreateFileA", &[name, GENERIC_READ, 0, 0, OPEN_EXISTING, 0, 0]);
        assert_eq!(missing, INVALID_HANDLE_VALUE);
        assert_eq!(env.last_error(), ERROR_FILE_NOT_FOUND);
        let h = env.call("kernel32", "CreateFileA", &[name, GENERIC_WRITE, 0, 0, CREATE_ALWAYS, 0, 0]);
        assert_ne!(h, INVALID_HANDLE_VALUE);
        assert_eq!(env.last_error(), 0);
        let data = env.cstr("saved game");
        let written = env.alloc(4);
        assert_eq!(env.call("kernel32", "WriteFile", &[h, data, 10, written, 0]), 1);
        assert_eq!(env.u32_at(written), 10);
        assert_eq!(env.call("kernel32", "SetFilePointer", &[h, 5, 0, 0]), 5);
        assert_eq!(env.call("kernel32", "SetEndOfFile", &[h]), 1);
        assert_eq!(env.call("kernel32", "FlushFileBuffers", &[h]), 1);
        assert_eq!(env.call("kernel32", "CloseHandle", &[h]), 1);
        assert_eq!(read_host(&env.dir.path().join("Maps/Save.sav")), b"saved");
        assert_eq!(env.call("kernel32", "CreateFileA", &[name, GENERIC_WRITE, 0, 0, CREATE_NEW, 0, 0]), INVALID_HANDLE_VALUE);
        assert_eq!(env.last_error(), ERROR_FILE_EXISTS);
        let h = env.call("kernel32", "CreateFileA", &[name, GENERIC_READ, 0, 0, OPEN_ALWAYS, 0, 0]);
        assert_eq!(env.last_error(), ERROR_ALREADY_EXISTS);
        env.call("kernel32", "CloseHandle", &[h]);
        let wname = env.wstr("..\\MAPS\\save.SAV");
        let h = env.call("kernel32", "CreateFileW", &[wname, GENERIC_WRITE, 0, 0, TRUNCATE_EXISTING, 0, 0]);
        assert_ne!(h, INVALID_HANDLE_VALUE);
        env.call("kernel32", "CloseHandle", &[h]);
        assert_eq!(read_host(&env.dir.path().join("Maps/Save.sav")), b"");
        let nodir = env.cstr("..\\NoDir\\x.txt");
        assert_eq!(env.call("kernel32", "CreateFileA", &[nodir, GENERIC_WRITE, 0, 0, CREATE_ALWAYS, 0, 0]), INVALID_HANDLE_VALUE);
        assert_eq!(env.last_error(), ERROR_PATH_NOT_FOUND);
        let dir = env.cstr("..\\Maps");
        assert_eq!(env.call("kernel32", "CreateFileA", &[dir, GENERIC_READ, 0, 0, OPEN_EXISTING, 0, 0]), INVALID_HANDLE_VALUE);
        assert_eq!(env.last_error(), ERROR_ACCESS_DENIED);
    }

    #[test]
    fn std_handles_and_console() {
        let mut env = TestEnv::new();
        let out = env.call("kernel32", "GetStdHandle", &[STD_OUTPUT_HANDLE]);
        assert_eq!(env.call("kernel32", "GetFileType", &[out]), FILE_TYPE_CHAR);
        let text = env.cstr("console line from test\n");
        let written = env.alloc(4);
        assert_eq!(env.call("kernel32", "WriteFile", &[out, text, 23, written, 0]), 1);
        assert_eq!(env.u32_at(written), 23);
        assert_eq!(env.call("kernel32", "WriteConsoleA", &[out, text, 23, written, 0]), 1);
        let mode = env.alloc(4);
        assert_eq!(env.call("kernel32", "GetConsoleMode", &[out, mode]), 1);
        let input = env.call("kernel32", "GetStdHandle", &[STD_INPUT_HANDLE]);
        assert_eq!(env.call("kernel32", "GetNumberOfConsoleInputEvents", &[input, mode]), 1);
        assert_eq!(env.u32_at(mode), 0);
        assert_eq!(env.call("kernel32", "SetStdHandle", &[STD_ERROR_HANDLE, out]), 1);
        assert_eq!(env.call("kernel32", "GetStdHandle", &[STD_ERROR_HANDLE]), out);
        let dup = env.alloc(4);
        assert_eq!(env.call("kernel32", "DuplicateHandle", &[CURRENT_PROCESS, out, CURRENT_PROCESS, dup, 0, 0, 0]), 1);
        assert_eq!(env.call("kernel32", "GetFileType", &[env.u32_at(dup)]), FILE_TYPE_CHAR);
    }

    #[test]
    fn find_files() {
        let mut env = env_with_files();
        let pattern = env.cstr("..\\Maps\\*.unr");
        let data = env.alloc(320);
        let h = env.call("kernel32", "FindFirstFileA", &[pattern, data]);
        assert_ne!(h, INVALID_HANDLE_VALUE);
        assert_eq!(env.read_cstr(data + 44), "Level01.unr");
        assert_eq!(env.u32_at(data + 32), 5000);
        assert_eq!(env.u32_at(data) & FILE_ATTRIBUTE_DIRECTORY, 0);
        assert_eq!(env.call("kernel32", "FindNextFileA", &[h, data]), 0);
        assert_eq!(env.last_error(), ERROR_NO_MORE_FILES);
        assert_eq!(env.call("kernel32", "FindClose", &[h]), 1);
        let all = env.wstr("..\\*");
        let wdata = env.alloc(592);
        let h = env.call("kernel32", "FindFirstFileW", &[all, wdata]);
        let mut names = vec![env.read_wstr(wdata + 44)];
        while env.call("kernel32", "FindNextFileW", &[h, wdata]) == 1 {
            names.push(env.read_wstr(wdata + 44));
        }
        assert_eq!(names, [".", "..", "Maps", "System"]);
        let none = env.cstr("*.xyz");
        assert_eq!(env.call("kernel32", "FindFirstFileA", &[none, data]), INVALID_HANDLE_VALUE);
        assert_eq!(env.last_error(), ERROR_FILE_NOT_FOUND);
    }

    #[test]
    fn directories_and_attributes() {
        let mut env = env_with_files();
        let buf = env.alloc(260);
        assert_eq!(env.call("kernel32", "GetCurrentDirectoryA", &[260, buf]), 14);
        assert_eq!(env.read_cstr(buf), "C:\\XIII\\System");
        assert_eq!(env.call("kernel32", "GetCurrentDirectoryA", &[5, buf]), 15);
        let maps = env.cstr("..\\MAPS");
        assert_eq!(env.call("kernel32", "SetCurrentDirectoryA", &[maps]), 1);
        let file = env.cstr("level01.unr");
        assert_eq!(env.call("kernel32", "GetFileAttributesA", &[file]), FILE_ATTRIBUTE_ARCHIVE);
        let up = env.cstr("..");
        assert_eq!(env.call("kernel32", "GetFileAttributesA", &[up]), FILE_ATTRIBUTE_DIRECTORY);
        let nope = env.cstr("nope.txt");
        assert_eq!(env.call("kernel32", "GetFileAttributesA", &[nope]), INVALID_FILE_ATTRIBUTES);
        assert_eq!(env.last_error(), ERROR_FILE_NOT_FOUND);
        let attr_data = env.alloc(36);
        assert_eq!(env.call("kernel32", "GetFileAttributesExA", &[file, 0, attr_data]), 1);
        assert_eq!(env.u32_at(attr_data + 32), 5000);

        let part = env.alloc(4);
        let rel = env.cstr("sub\\x.txt");
        assert_eq!(env.call("kernel32", "GetFullPathNameA", &[rel, 260, buf, part]), 22);
        assert_eq!(env.read_cstr(buf), "C:\\XIII\\MAPS\\sub\\x.txt");
        assert_eq!(env.u32_at(part), buf + 17);
        assert_eq!(env.call("kernel32", "GetFullPathNameA", &[rel, 4, buf, part]), 23);

        let sub = env.cstr("NewDir");
        assert_eq!(env.call("kernel32", "CreateDirectoryA", &[sub, 0]), 1);
        assert_eq!(env.call("kernel32", "CreateDirectoryA", &[sub, 0]), 0);
        assert_eq!(env.last_error(), ERROR_ALREADY_EXISTS);
        let moved = env.cstr("NewDir\\moved.unr");
        assert_eq!(env.call("kernel32", "CopyFileA", &[file, moved, 1]), 1);
        assert_eq!(env.call("kernel32", "CopyFileA", &[file, moved, 1]), 0);
        assert_eq!(env.call("kernel32", "RemoveDirectoryA", &[sub]), 0);
        assert_eq!(env.last_error(), ERROR_DIR_NOT_EMPTY);
        assert_eq!(env.call("kernel32", "DeleteFileA", &[moved]), 1);
        assert_eq!(env.call("kernel32", "DeleteFileA", &[moved]), 0);
        assert_eq!(env.call("kernel32", "RemoveDirectoryA", &[sub]), 1);
        let renamed = env.cstr("Level99.unr");
        assert_eq!(env.call("kernel32", "MoveFileA", &[file, renamed]), 1);
        assert!(env.dir.path().join("Maps/Level99.unr").exists());
        assert_eq!(env.call("kernel32", "SetFileAttributesA", &[renamed, FILE_ATTRIBUTE_READONLY]), 1);
        assert_eq!(env.call("kernel32", "GetFileAttributesA", &[renamed]) & FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_READONLY);
        assert_eq!(env.call("kernel32", "SetFileAttributesA", &[renamed, 0x80]), 1);

        let root = env.cstr("C:\\");
        assert_eq!(env.call("kernel32", "GetDriveTypeA", &[root]), DRIVE_FIXED);
        let d = env.cstr("D:\\");
        assert_eq!(env.call("kernel32", "GetDriveTypeA", &[d]), DRIVE_NO_ROOT_DIR);
        assert_eq!(env.call("kernel32", "GetLogicalDrives", &[]), 4);
        let vals = env.alloc(16);
        assert_eq!(env.call("kernel32", "GetDiskFreeSpaceA", &[root, vals, vals + 4, vals + 8, vals + 12]), 1);
        assert_eq!(env.u32_at(vals + 4), 512);
        let label = env.alloc(32);
        assert_eq!(env.call("kernel32", "GetVolumeInformationA", &[root, label, 32, vals, 0, 0, 0, 0]), 1);
        assert_eq!(env.read_cstr(label), "XIII");
    }

    /// A minimal ISO9660 image (2048-byte sectors) labelled `label` holding
    /// one file, `README.TXT`.
    fn iso_image(label: &str) -> Vec<u8> {
        let mut image = vec![0u8; 20 * 2048];
        let record = |at: &mut [u8], lba: u32, size: u32, dir: bool, name: &[u8]| {
            at[0] = (33 + name.len() + (name.len() + 1) % 2) as u8;
            at[2..6].copy_from_slice(&lba.to_le_bytes());
            at[10..14].copy_from_slice(&size.to_le_bytes());
            at[25] = if dir { 2 } else { 0 };
            at[32] = name.len() as u8;
            at[33..33 + name.len()].copy_from_slice(name);
            at[0] as usize
        };
        let pvd = &mut image[16 * 2048..17 * 2048];
        pvd[0] = 1;
        pvd[1..6].copy_from_slice(b"CD001");
        pvd[6] = 1;
        pvd[40..72].fill(b' ');
        pvd[40..40 + label.len()].copy_from_slice(label.as_bytes());
        record(&mut pvd[156..190], 18, 2048, true, &[0]);
        let end = &mut image[17 * 2048..18 * 2048];
        end[0] = 255;
        end[1..6].copy_from_slice(b"CD001");
        let dir = &mut image[18 * 2048..19 * 2048];
        let mut at = record(dir, 18, 2048, true, &[0]);
        at += record(&mut dir[at..], 18, 2048, true, &[1]);
        record(&mut dir[at..], 19, 5, false, b"README.TXT;1");
        image[19 * 2048..19 * 2048 + 5].copy_from_slice(b"hello");
        image
    }

    #[test]
    fn cdrom_drive_reports_the_disc_in_it() {
        let dir = crate::win32::testing::TempDir::new("cd");
        let image = dir.path().join("disc.iso");
        std::fs::write(&image, iso_image("XIII_CD2")).unwrap();
        let mut env = TestEnv::with_config(|config| config.cd_image = Some(image.clone()));
        let d = env.cstr("d:\\");
        assert_eq!(env.call("kernel32", "GetDriveTypeA", &[d]), DRIVE_CDROM);
        let e = env.cstr("E:\\");
        assert_eq!(env.call("kernel32", "GetDriveTypeA", &[e]), DRIVE_NO_ROOT_DIR);
        assert_eq!(env.call("kernel32", "GetLogicalDrives", &[]), 0b1100);
        let label = env.alloc(32);
        let fs = env.alloc(16);
        let vals = env.alloc(12);
        assert_eq!(env.call("kernel32", "GetVolumeInformationA", &[d, label, 32, vals, vals + 4, vals + 8, fs, 16]), 1);
        assert_eq!(env.read_cstr(label), "XIII_CD2");
        assert_eq!(env.read_cstr(fs), "CDFS");
        assert_eq!(env.u32_at(vals + 8) & 0x8_0000, 0x8_0000, "read-only volume");
        let strings = env.alloc(16);
        assert_eq!(env.call("kernel32", "GetLogicalDriveStringsA", &[16, strings]), 8);
        assert_eq!(env.mem().read_bytes(strings, 9).unwrap(), b"C:\\\0D:\\\0\0");
        let drive = env.cstr("D:");
        let device = env.alloc(64);
        assert!(env.call("kernel32", "QueryDosDeviceA", &[drive, device, 64]) > 0);
        assert_eq!(env.read_cstr(device), "\\Device\\CdRom0");
    }

    #[test]
    fn writes_go_to_the_data_overlay() {
        let data = crate::win32::testing::TempDir::new("overlay");
        let overlay = data.path().to_path_buf();
        let mut env = TestEnv::with_config(|config| config.data_dir = Some(overlay.clone()));
        std::fs::write(env.dir.path().join("System/Game.ini"), b"[A]\r\n").unwrap();
        // Appending to a game file copies it into the overlay first.
        let name = env.cstr("Game.ini");
        let h = env.call("kernel32", "CreateFileA", &[name, GENERIC_WRITE, 0, 0, OPEN_EXISTING, 0, 0]);
        assert_ne!(h, INVALID_HANDLE_VALUE);
        env.call("kernel32", "SetFilePointer", &[h, 0, 0, 2]);
        let text = env.cstr("B=1\r\n");
        let written = env.alloc(4);
        assert_eq!(env.call("kernel32", "WriteFile", &[h, text, 5, written, 0]), 1);
        env.call("kernel32", "CloseHandle", &[h]);
        assert_eq!(read_host(&env.dir.path().join("System/Game.ini")), b"[A]\r\n", "game file untouched");
        assert_eq!(read_host(&overlay.join("System/Game.ini")), b"[A]\r\nB=1\r\n");
        // New files are created in the overlay and found by later lookups.
        let log = env.cstr("New.log");
        let h = env.call("kernel32", "CreateFileA", &[log, GENERIC_WRITE, 0, 0, CREATE_ALWAYS, 0, 0]);
        env.call("kernel32", "CloseHandle", &[h]);
        assert!(overlay.join("System/New.log").exists());
        assert!(!env.dir.path().join("System/New.log").exists());
        assert_ne!(env.call("kernel32", "GetFileAttributesA", &[log]), INVALID_FILE_ATTRIBUTES);
        // Game files cannot be deleted through the overlay.
        assert_eq!(env.call("kernel32", "DeleteFileA", &[name]), 1, "the overlay copy is deleted");
        assert_eq!(env.call("kernel32", "DeleteFileA", &[name]), 0, "the game file is protected");
        assert!(env.dir.path().join("System/Game.ini").exists());
    }

    #[test]
    fn file_mappings() {
        let mut env = env_with_files();
        let name = env.cstr("Default.ini");
        let h = env.call("kernel32", "CreateFileA", &[name, GENERIC_READ, 0, 0, OPEN_EXISTING, 0, 0]);
        let mapping = env.call("kernel32", "CreateFileMappingA", &[h, 0, 2, 0, 0, 0]);
        assert_ne!(mapping, 0);
        let view = env.call("kernel32", "MapViewOfFile", &[mapping, 4, 0, 0, 0]);
        assert_ne!(view, 0);
        assert_eq!(env.mem().read_bytes(view, 8).unwrap(), b"[Engine]");
        assert_eq!(env.call("kernel32", "UnmapViewOfFile", &[view]), 1);
        assert_eq!(env.call("kernel32", "UnmapViewOfFile", &[view]), 0);
        let anon = env.call("kernel32", "CreateFileMappingA", &[INVALID_HANDLE_VALUE, 0, 4, 0, 0x3000, 0]);
        let view = env.call("kernel32", "MapViewOfFile", &[anon, 2, 0, 0, 0]);
        assert_eq!(env.mem().read_bytes(view, 0x3000).unwrap(), vec![0; 0x3000]);
        assert_eq!(env.call("kernel32", "CloseHandle", &[anon]), 1);
        assert_eq!(env.call("kernel32", "CloseHandle", &[mapping]), 1);
        assert_eq!(env.call("kernel32", "CloseHandle", &[h]), 1);
    }

    #[test]
    fn file_times_and_locks() {
        let mut env = env_with_files();
        let name = env.cstr("Default.ini");
        let h = env.call("kernel32", "CreateFileA", &[name, GENERIC_READ | GENERIC_WRITE, 0, 0, OPEN_EXISTING, 0, 0]);
        let ft = env.alloc(8);
        assert_eq!(env.call("kernel32", "GetFileTime", &[h, 0, 0, ft]), 1);
        let original = env.mem().read_u64(ft).unwrap();
        assert!(original > 116_444_736_000_000_000);
        env.mem().write_u64(ft, 116_444_736_000_000_000 + 10_000_000 * 1_000_000_000).unwrap();
        assert_eq!(env.call("kernel32", "SetFileTime", &[h, 0, 0, ft]), 1);
        let check = env.alloc(8);
        env.call("kernel32", "GetFileTime", &[h, 0, 0, check]);
        assert_eq!(env.mem().read_u64(check).unwrap(), env.mem().read_u64(ft).unwrap());
        assert_eq!(env.call("kernel32", "LockFile", &[h, 0, 0, 10, 0]), 1);
        assert_eq!(env.call("kernel32", "UnlockFile", &[h, 0, 0, 10, 0]), 1);
        let pos = env.alloc(8);
        assert_eq!(env.call("kernel32", "SetFilePointerEx", &[h, 4, 0, pos, 0]), 1);
        assert_eq!(env.mem().read_u64(pos).unwrap(), 4);
        let size = env.alloc(8);
        assert_eq!(env.call("kernel32", "GetFileSizeEx", &[h, size]), 1);
        assert_eq!(env.mem().read_u64(size).unwrap(), 21);
    }
}
