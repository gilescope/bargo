//! The Windows half of [`super`]: the container, its grants, and starting
//! a process in it.

use std::ffi::OsStr;
use std::io::Read as _;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::os::windows::process::ExitStatusExt as _;
use std::path::Path;
use std::process::{Command, ExitStatus, Output};

use anyhow::Context as _;
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{NtOpenDirectoryObject, NtOpenSymbolicLinkObject};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, LocalFree, NTSTATUS,
    SetHandleInformation, UNICODE_STRING, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, GetSecurityInfo, NO_MULTIPLE_TRUSTEE,
    SE_FILE_OBJECT, SE_KERNEL_OBJECT, SE_WINDOW_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW,
    SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, EqualSid, FreeSid, GetAce, GetAclInformation,
    InitializeSecurityDescriptor, NO_INHERITANCE, OBJECT_INHERIT_ACE, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_CAPABILITIES, SECURITY_DESCRIPTOR, SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    SetKernelObjectSecurity, SetSecurityDescriptorDacl,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ALL_ACCESS, FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, GetLogicalDrives, READ_CONTROL,
    SYNCHRONIZE, WRITE_DAC,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    DESKTOP_ENUMERATE, DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS, GetProcessWindowStation,
    GetThreadDesktop,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentThreadId, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
    WaitForSingleObject,
};

use super::{command_line, env_block};
use crate::util::errors::CargoResult;

/// The container every confined action of the user's runs in.
const NAME: &str = "bargo.actions";

/// `ERROR_ALREADY_EXISTS` as an `HRESULT`.
const ALREADY_EXISTS: i32 = i32::from_ne_bytes(0x8007_00B7_u32.to_ne_bytes());

/// The container's SID, freed on drop.
pub(in crate::compiler::buck) struct Container(PSID);

impl Drop for Container {
    fn drop(&mut self) {
        // SAFETY: the SID came from `CreateAppContainerProfile` or
        // `DeriveAppContainerSidFromAppContainerName`, whose SIDs are freed
        // with `FreeSid`, and is freed once, here.
        unsafe { FreeSid(self.0) };
    }
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}

/// [`NAME`]'s container, made the first time: a profile under the user's.
pub(in crate::compiler::buck) fn create() -> CargoResult<Container> {
    let name = wide(OsStr::new(NAME));
    let display = wide(OsStr::new("bargo's build actions"));
    let mut sid: PSID = std::ptr::null_mut();
    // SAFETY: the strings are NUL-terminated and outlive the call; no
    // capabilities, so a null list of length 0; `sid` is written on success.
    let made = unsafe {
        CreateAppContainerProfile(
            name.as_ptr(),
            display.as_ptr(),
            display.as_ptr(),
            std::ptr::null(),
            0,
            &mut sid,
        )
    };
    match made {
        0 => Ok(Container(sid)),
        ALREADY_EXISTS => open(),
        err => anyhow::bail!("failed to make bargo's AppContainer `{NAME}`: HRESULT {err:#x}"),
    }
}

/// [`NAME`]'s container, as [`create`] made it.
pub(in crate::compiler::buck) fn open() -> CargoResult<Container> {
    let name = wide(OsStr::new(NAME));
    let mut sid: PSID = std::ptr::null_mut();
    // SAFETY: `name` is NUL-terminated and outlives the call; `sid` is
    // written on success.
    let derived = unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid) };
    if derived != 0 {
        anyhow::bail!("failed to find bargo's AppContainer `{NAME}`: HRESULT {derived:#x}");
    }
    Ok(Container(sid))
}

/// `ALL APPLICATION PACKAGES` (S-1-15-2-1), which every container is part
/// of, as a SID's bytes: revision 1, two parts, authority 15, then 2 and 1.
/// What the system lets it reach (`Windows`, `Program Files`) bargo never
/// grants again: as an administrator it would rewrite the system's ACLs.
static ALL_APPLICATION_PACKAGES: [u8; 16] = [1, 2, 0, 0, 0, 0, 0, 15, 2, 0, 0, 0, 1, 0, 0, 0];

/// What a container may do beneath a directory.
#[derive(Clone, Copy)]
pub(in crate::compiler::buck) enum Access {
    Read,
    Write,
}

impl Access {
    fn mask(self) -> u32 {
        match self {
            Access::Read => FILE_GENERIC_READ | FILE_GENERIC_EXECUTE,
            Access::Write => FILE_ALL_ACCESS,
        }
    }
}

/// Memory `LocalAlloc` gave a security call's result, freed on drop.
struct Local<T>(*mut T);

impl<T> Drop for Local<T> {
    fn drop(&mut self) {
        // SAFETY: allocated with `LocalAlloc`, by `Get(Named)SecurityInfoW`
        // or `SetEntriesInAclW`, and freed once, here.
        unsafe { LocalFree(self.0.cast()) };
    }
}

/// An object's DACL, as `read` fills it (`GetNamedSecurityInfoW` or
/// `GetSecurityInfoW`: the DACL and the descriptor it lies in).
fn dacl(
    read: impl FnOnce(*mut *mut ACL, *mut PSECURITY_DESCRIPTOR) -> u32,
) -> std::io::Result<(*mut ACL, Local<core::ffi::c_void>)> {
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    match read(&mut dacl, &mut descriptor) {
        0 => Ok((dacl, Local(descriptor))),
        err => Err(std::io::Error::from_raw_os_error(err.cast_signed())),
    }
}

/// `dacl` with `container` let do `mask`, `inheritance` saying what beneath
/// inherits it; `None` where an entry already lets it, with that inheritance.
fn merged(
    dacl: *const ACL,
    container: &Container,
    mask: u32,
    inheritance: u32,
) -> std::io::Result<Option<Local<ACL>>> {
    let everyone = ALL_APPLICATION_PACKAGES.as_ptr().cast_mut().cast();
    let covered = |sid| covered(dacl, sid, mask, inheritance);
    if !dacl.is_null() && (covered(container.0) || covered(everyone)) {
        return Ok(None);
    }
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: mask,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: inheritance,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: container.0.cast(),
        },
    };
    let mut merged: *mut ACL = std::ptr::null_mut();
    // SAFETY: one entry, whose SID outlives the call; `dacl` is valid or
    // null; `merged` is allocated with `LocalAlloc`, owned by `Local`.
    match unsafe { SetEntriesInAclW(1, &entry, dacl, &mut merged) } {
        0 => Ok(Some(Local(merged))),
        err => Err(std::io::Error::from_raw_os_error(err.cast_signed())),
    }
}

/// Lets `container` do `access` beneath `dir`, its existing contents
/// included. Does nothing where an inheritable grant already covers it, as
/// setting one walks the whole tree.
pub(in crate::compiler::buck) fn grant(
    container: &Container,
    dir: &Path,
    access: Access,
) -> CargoResult<()> {
    let failed = || format!("failed to let bargo's actions reach `{}`", dir.display());
    let name = wide(dir.as_os_str());
    // SAFETY: `name` is NUL-terminated; only the DACL is asked for.
    let (dacl, _descriptor) = dacl(|dacl, descriptor| unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null_mut(),
            descriptor,
        )
    })
    .with_context(failed)?;
    let inheritance = SUB_CONTAINERS_AND_OBJECTS_INHERIT;
    let Some(acl) = merged(dacl, container, access.mask(), inheritance).with_context(failed)?
    else {
        return Ok(());
    };
    // SAFETY: `name` is NUL-terminated and `acl` a valid ACL; only the DACL
    // is set.
    let set = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            acl.0,
            std::ptr::null(),
        )
    };
    if set != 0 {
        return Err(std::io::Error::from_raw_os_error(set.cast_signed())).with_context(failed);
    }
    Ok(())
}

/// The devices Windows denies every container, which `std` needs, and what
/// each needs: `NUL`, which `std` opens for a child's null stdin
/// (microsoft/win32-app-isolation#73, no fix from Microsoft); and the mount
/// manager, which names a file's drive for `fs::canonicalize`, with
/// [`grant_drive_letters`].
pub(in crate::compiler::buck) const DEVICES: &[(&str, u32)] = &[
    (r"\\.\NUL", FILE_GENERIC_READ | FILE_GENERIC_WRITE),
    (r"\\.\MountPointManager", FILE_GENERIC_READ),
];

/// Lets `container` use `device` (one of [`DEVICES`]). Only an administrator
/// may change a device's ACL; for anyone else nothing is done, and a
/// confined action that needs it fails. Returns whether the container may
/// use it.
pub(in crate::compiler::buck) fn grant_device(
    container: &Container,
    device: &str,
    mask: u32,
) -> CargoResult<bool> {
    let failed = || format!("failed to let bargo's actions use `{device}`");
    let name = wide(OsStr::new(device));
    // SAFETY: `name` is NUL-terminated; only the DACL is asked for.
    let (dacl, _descriptor) = dacl(|dacl, descriptor| unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null_mut(),
            descriptor,
        )
    })
    .with_context(failed)?;
    let Some(acl) = merged(dacl, container, mask, NO_INHERITANCE).with_context(failed)? else {
        return Ok(true);
    };
    // SAFETY: `name` is NUL-terminated and `acl` a valid ACL; only the DACL
    // is set.
    let set = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            acl.0,
            std::ptr::null(),
        )
    };
    Ok(set == 0)
}

/// `DIRECTORY_QUERY | DIRECTORY_TRAVERSE`, on an object directory.
const DIRECTORY_LOOKUP: u32 = 0x1 | 0x2;
/// `SYMBOLIC_LINK_QUERY`, on an object symbolic link.
const LINK_QUERY: u32 = 0x1;
/// `OBJ_CASE_INSENSITIVE`, as Win32 looks names up.
const CASE_INSENSITIVE: u32 = 0x40;

/// Lets `container` turn a volume's device name back into its drive letter,
/// as `GetFinalPathNameByHandleW` does for `std::fs::canonicalize`: it looks
/// up `\GLOBAL??\MountPointManager` and the drive-letter links beside it,
/// which no container may by default, whatever the device's own ACL. Only an
/// administrator may change them, and only until the machine restarts; for
/// anyone else nothing is done. Returns whether the container may now.
pub(in crate::compiler::buck) fn grant_drive_letters(container: &Container) -> CargoResult<bool> {
    let mut granted = grant_object(container, r"\GLOBAL??", true, DIRECTORY_LOOKUP)?;
    // SAFETY: takes nothing, returns a bit mask.
    let drives = unsafe { GetLogicalDrives() };
    let letters = (b'A'..=b'Z').filter(|n| drives & (1 << (n - b'A')) != 0);
    let links = letters.map(|letter| format!(r"\GLOBAL??\{}:", char::from(letter)));
    for link in links.chain([r"\GLOBAL??\MountPointManager".to_owned()]) {
        granted &= grant_object(container, &link, false, LINK_QUERY)?;
    }
    Ok(granted)
}

/// Adds `mask | READ_CONTROL` for `container` to the ACL of the object
/// directory (`directory`) or symbolic link at NT path `name`. Returns false
/// where it may not be opened to change it.
fn grant_object(
    container: &Container,
    name: &str,
    directory: bool,
    mask: u32,
) -> CargoResult<bool> {
    let failed = || format!("failed to let bargo's actions look up `{name}`");
    let mut wide: Vec<u16> = name.encode_utf16().collect();
    let bytes = u16::try_from(wide.len() * 2).context("object name too long")?;
    let name_string = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: wide.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: u32::try_from(size_of::<OBJECT_ATTRIBUTES>())?,
        ObjectName: &name_string,
        Attributes: CASE_INSENSITIVE,
        ..Default::default()
    };
    let mut handle: HANDLE = std::ptr::null_mut();
    let access = READ_CONTROL | WRITE_DAC;
    // SAFETY: `attributes` names a counted string that outlives the call;
    // `handle` receives a new handle, owned below.
    let status: NTSTATUS = unsafe {
        if directory {
            NtOpenDirectoryObject(&mut handle, access, &attributes)
        } else {
            NtOpenSymbolicLinkObject(&mut handle, access, &attributes)
        }
    };
    if status < 0 {
        tracing::debug!("cannot open `{name}` to change its ACL: NTSTATUS {status:#x}");
        return Ok(false);
    }
    // SAFETY: a new handle, owned from here on.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let raw = handle.as_raw_handle();
    // SAFETY: `raw` was opened with READ_CONTROL; only the DACL is asked for.
    let (dacl, _descriptor) = dacl(|dacl, descriptor| unsafe {
        GetSecurityInfo(
            raw,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null_mut(),
            descriptor,
        )
    })
    .with_context(failed)?;
    let mask = mask | READ_CONTROL;
    let Some(acl) = merged(dacl, container, mask, NO_INHERITANCE).with_context(failed)? else {
        return Ok(true);
    };
    // SAFETY: `raw` was opened with WRITE_DAC and `acl` is a valid ACL; only
    // the DACL is set.
    let set = unsafe {
        SetSecurityInfo(
            raw,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            acl.0,
            std::ptr::null(),
        )
    };
    if set != 0 {
        tracing::debug!("cannot change `{name}`'s ACL: error {set}");
    }
    Ok(set == 0)
}

/// Lets `container` list `dir` itself, not what is beneath it. Resolving a
/// path's real name (`GetFinalPathNameByHandleW`, so `fs::canonicalize`)
/// reads each directory on the way, so every directory above what [`grant`]
/// gave needs it. Set on the directory alone (`SetKernelObjectSecurity`):
/// the usual calls would walk all beneath it, a whole drive at `D:\`.
/// Where the user may not change the directory's ACL, nothing is done.
pub(in crate::compiler::buck) fn grant_listing(
    container: &Container,
    dir: &Path,
) -> CargoResult<()> {
    let failed = || format!("failed to let bargo's actions list `{}`", dir.display());
    let file = std::fs::OpenOptions::new()
        .access_mode(READ_CONTROL | WRITE_DAC)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir);
    let file = match file {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => return Ok(()),
        Err(err) => return Err(err).with_context(failed),
    };
    let handle = file.as_raw_handle();
    // SAFETY: `handle` is open with `READ_CONTROL`; only the DACL is asked for.
    let (dacl, _descriptor) = dacl(|dacl, descriptor| unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null_mut(),
            descriptor,
        )
    })
    .with_context(failed)?;
    let mask = FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    let Some(acl) = merged(dacl, container, mask, NO_INHERITANCE).with_context(failed)? else {
        return Ok(());
    };
    let mut descriptor = SECURITY_DESCRIPTOR::default();
    let descriptor_ptr: PSECURITY_DESCRIPTOR = (&raw mut descriptor).cast();
    // SAFETY: `descriptor` is a `SECURITY_DESCRIPTOR`, initialised here as
    // revision 1, then given `acl`, which outlives it; `handle` is open
    // with `WRITE_DAC`.
    let set = unsafe {
        InitializeSecurityDescriptor(descriptor_ptr, 1) != 0
            && SetSecurityDescriptorDacl(descriptor_ptr, 1, acl.0, 0) != 0
            && SetKernelObjectSecurity(handle, DACL_SECURITY_INFORMATION, descriptor_ptr) != 0
    };
    if !set {
        return Err(std::io::Error::last_os_error()).with_context(failed);
    }
    Ok(())
}

/// `WINSTA_*` rights, from `GENERIC_READ` and `GENERIC_EXECUTE`'s mapping
/// for a window station: enumerate desktops, read attributes, global atoms,
/// enumerate.
const WINDOW_STATION_USE: u32 = 0x1 | 0x2 | 0x20 | 0x100;

/// Lets `container` use this process's window station and desktop, as
/// `user32.dll` must to start in a program: without them `link.exe` fails
/// at once (`0xc0000142`) under a service, as CI runs builds. Both last
/// only as long as the session.
fn reach_desktop(container: &Container) -> CargoResult<()> {
    // SAFETY: both return this process's and thread's own handles, not to
    // be closed; neither can fail for a process with a desktop.
    let station: HANDLE = unsafe { GetProcessWindowStation() };
    let desktop: HANDLE = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    let desktop_use = DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | DESKTOP_ENUMERATE;
    for (handle, mask) in [(station, WINDOW_STATION_USE), (desktop, desktop_use)] {
        if handle.is_null() {
            continue;
        }
        let failed = || "failed to let bargo's actions use the desktop";
        // SAFETY: `handle` is a live window object; only the DACL is asked
        // for.
        let (dacl, _descriptor) = dacl(|dacl, descriptor| unsafe {
            GetSecurityInfo(
                handle,
                SE_WINDOW_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null_mut(),
                descriptor,
            )
        })
        .with_context(failed)?;
        let mask = mask | READ_CONTROL;
        let Some(acl) = merged(dacl, container, mask, NO_INHERITANCE).with_context(failed)? else {
            continue;
        };
        // SAFETY: `handle` is a live window object and `acl` a valid ACL;
        // only the DACL is set.
        let set = unsafe {
            SetSecurityInfo(
                handle,
                SE_WINDOW_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                acl.0,
                std::ptr::null(),
            )
        };
        if set != 0 {
            return Err(std::io::Error::from_raw_os_error(set.cast_signed())).with_context(failed);
        }
    }
    Ok(())
}

/// Whether `dacl` already lets `sid` do all of `mask`, inherited as
/// `inheritance` asks: an allow entry for it with those flags.
fn covered(dacl: *const ACL, sid: PSID, mask: u32, inheritance: u32) -> bool {
    let inherits =
        u8::try_from(inheritance & (OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE)).unwrap_or(0);
    let mut size = ACL_SIZE_INFORMATION::default();
    let size_of = u32::try_from(std::mem::size_of::<ACL_SIZE_INFORMATION>()).unwrap_or(0);
    // SAFETY: `dacl` is a valid ACL and `size` is the structure
    // `AclSizeInformation` writes.
    let ok =
        unsafe { GetAclInformation(dacl, (&raw mut size).cast(), size_of, AclSizeInformation) };
    if ok == 0 {
        return false;
    }
    (0..size.AceCount).any(|index| {
        let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `index` is below the ACL's count; `ace` then points to an
        // entry inside `dacl`, starting with its header, which is read only
        // while `dacl` lives. An allow entry (type 0) is an
        // `ACCESS_ALLOWED_ACE`, whose SID starts at `SidStart`.
        unsafe {
            if GetAce(dacl, index, &mut ace) == 0 {
                return false;
            }
            let header = &*ace.cast::<ACE_HEADER>();
            if header.AceType != 0 || header.AceFlags & inherits != inherits {
                return false;
            }
            let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
            (*allowed).Mask & mask == mask
                && EqualSid((&raw mut (*allowed).SidStart).cast(), sid) != 0
        }
    })
}

/// A handle `std` made, inherited by the program: only the three given it,
/// listed in its attributes.
fn inheritable(handle: HANDLE) -> CargoResult<()> {
    // SAFETY: `handle` is open, owned by a live `std` value.
    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
        return Err(std::io::Error::last_os_error()).context("failed to pass a pipe to an action");
    }
    Ok(())
}

/// Runs `cmd` in `container`, as `cmd.output()` would outside it: stdin
/// from `NUL`, stdout and stderr collected.
pub(in crate::compiler::buck) fn output(
    container: &Container,
    cmd: &Command,
) -> CargoResult<Output> {
    reach_desktop(container)?;
    let program = cmd.get_program();
    let program = program
        .to_str()
        .context("the program's path is not UTF-8")?;
    let args: Vec<&str> = cmd
        .get_args()
        .map(|arg| arg.to_str().context("an argument is not UTF-8"))
        .collect::<CargoResult<_>>()?;
    let env: Vec<(String, String)> = cmd
        .get_envs()
        .filter_map(|(key, value)| Some((key, value?)))
        .map(|(key, value)| {
            let pair = (key.to_str(), value.to_str());
            match pair {
                (Some(key), Some(value)) => Ok((key.to_owned(), value.to_owned())),
                _ => anyhow::bail!("`{}` is not UTF-8", key.display()),
            }
        })
        .collect::<CargoResult<_>>()?;
    let mut line: Vec<u16> = command_line(program, &args)
        .encode_utf16()
        .chain([0])
        .collect();
    let mut env = env_block(&env);
    let cwd = cmd.get_current_dir().map(|dir| wide(dir.as_os_str()));

    let (mut out, out_writer) = std::io::pipe()?;
    let (mut err, err_writer) = std::io::pipe()?;
    let nul = std::fs::File::open("NUL")?;
    let handles: [HANDLE; 3] = [
        nul.as_raw_handle(),
        out_writer.as_raw_handle(),
        err_writer.as_raw_handle(),
    ];
    for handle in handles {
        inheritable(handle)?;
    }

    let capabilities = SECURITY_CAPABILITIES {
        AppContainerSid: container.0,
        ..Default::default()
    };
    let mut size = 0;
    // SAFETY: a null list asks only for the size, written to `size`; this
    // first call fails by design.
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 2, 0, &mut size) };
    // `u64`s, for the list's alignment.
    let mut buffer = vec![0_u64; size.div_ceil(8)];
    let list: LPPROC_THREAD_ATTRIBUTE_LIST = buffer.as_mut_ptr().cast();
    // SAFETY: `list` has the `size` bytes the first call asked for.
    if unsafe { InitializeProcThreadAttributeList(list, 2, 0, &mut size) } == 0 {
        return Err(std::io::Error::last_os_error()).context("failed to start a confined action");
    }
    let started = start(
        list,
        &capabilities,
        &handles,
        &mut line,
        &mut env,
        cwd.as_deref(),
    );
    // SAFETY: initialised above; `buffer` outlives it.
    unsafe { DeleteProcThreadAttributeList(list) };
    // The program has its copies; with ours open its pipes would never end.
    drop((nul, out_writer, err_writer));
    let process = started.with_context(|| format!("failed to run `{program}` confined"))?;

    let errors = std::thread::spawn(move || {
        let mut text = Vec::new();
        err.read_to_end(&mut text).map(|_| text)
    });
    let mut stdout = Vec::new();
    out.read_to_end(&mut stdout)?;
    let stderr = errors
        .join()
        .map_err(|_| anyhow::format_err!("reading an action's stderr panicked"))??;
    // SAFETY: `process` is a live process handle.
    if unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
        return Err(std::io::Error::last_os_error()).context("failed to wait for an action");
    }
    let mut code = 0;
    // SAFETY: `process` has exited; `code` is written on success.
    if unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) } == 0 {
        return Err(std::io::Error::last_os_error()).context("failed to read an action's status");
    }
    Ok(Output {
        status: ExitStatus::from_raw(code),
        stdout,
        stderr,
    })
}

/// Starts the program in the attribute `list`'s container, handing it only
/// `handles`: stdin, stdout, stderr. Returns its process.
fn start(
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    capabilities: &SECURITY_CAPABILITIES,
    handles: &[HANDLE; 3],
    line: &mut [u16],
    env: &mut [u16],
    cwd: Option<&[u16]>,
) -> CargoResult<OwnedHandle> {
    let set = |attribute: u32, value: *const core::ffi::c_void, size: usize| {
        let attribute = usize::try_from(attribute)?;
        // SAFETY: `list` is initialised for two attributes; `value` points
        // to `size` bytes that outlive `CreateProcessW` below.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                attribute,
                value,
                size,
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        CargoResult::Ok(())
    };
    set(
        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
        (&raw const *capabilities).cast(),
        std::mem::size_of::<SECURITY_CAPABILITIES>(),
    )?;
    set(
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
        handles.as_ptr().cast(),
        std::mem::size_of_val(handles),
    )?;
    let mut info = STARTUPINFOEXW::default();
    info.StartupInfo.cb = u32::try_from(std::mem::size_of::<STARTUPINFOEXW>())?;
    info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        info.StartupInfo.hStdInput,
        info.StartupInfo.hStdOutput,
        info.StartupInfo.hStdError,
    ] = *handles;
    info.lpAttributeList = list;
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: `line` and `env` are NUL-terminated and writable as the call
    // needs; `cwd`, when given, is NUL-terminated; `info` is a complete
    // `STARTUPINFOEXW` whose attribute list is initialised and set; the
    // handles it names are inheritable and open.
    let created = unsafe {
        CreateProcessW(
            std::ptr::null(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
            env.as_mut_ptr().cast(),
            cwd.map_or(std::ptr::null(), <[u16]>::as_ptr),
            &raw const info.StartupInfo,
            &mut process,
        )
    };
    if created == 0 {
        // SAFETY: reads this thread's last error, nothing more.
        let code = unsafe { GetLastError() };
        return Err(std::io::Error::from_raw_os_error(code.cast_signed()).into());
    }
    // SAFETY: both handles are new and ours; the thread's is not needed.
    unsafe { CloseHandle(process.hThread) };
    // SAFETY: a new process handle, owned from here on.
    Ok(unsafe { OwnedHandle::from_raw_handle(process.hProcess) })
}
