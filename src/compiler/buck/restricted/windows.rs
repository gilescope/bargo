//! The Windows half of [`super`]: the restricted token, its grants, and
//! starting a process with it.

use std::ffi::OsStr;
use std::io::Read as _;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::os::windows::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};

use anyhow::Context as _;
use sha1::{Digest as _, Sha1};
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_ALL, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, LocalFree,
    SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, EXPLICIT_ACCESS_W, GRANT_ACCESS,
    GetNamedSecurityInfoW, GetSecurityInfo, NO_MULTIPLE_TRUSTEE, SDDL_REVISION_1, SE_FILE_OBJECT,
    SE_KERNEL_OBJECT, SE_OBJECT_TYPE, SE_WINDOW_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW,
    SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, ACL_SIZE_INFORMATION, AclSizeInformation,
    AddMandatoryAce, AllocateAndInitializeSid, CONTAINER_INHERIT_ACE, CreateRestrictedToken,
    DACL_SECURITY_INFORMATION, DuplicateTokenEx, EqualSid, FreeSid, GROUP_SECURITY_INFORMATION,
    GetAce, GetAclInformation, GetTokenInformation, InitializeAcl, LABEL_SECURITY_INFORMATION,
    NO_INHERITANCE, OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, SID_AND_ATTRIBUTES, SID_IDENTIFIER_AUTHORITY,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT, SecurityImpersonation, SetTokenInformation,
    TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TOKEN_DEFAULT_DACL, TOKEN_DUPLICATE, TOKEN_GROUPS,
    TOKEN_IMPERSONATE, TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
    TokenDefaultDacl, TokenGroups, TokenImpersonation, TokenIntegrityLevel, TokenRestrictedSids,
    TokenSessionId, TokenUser, WRITE_RESTRICTED,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ALL_ACCESS, FILE_GENERIC_READ, FILE_GENERIC_WRITE, READ_CONTROL, SYNCHRONIZE,
    WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, CloseWindowStation, DESKTOP_ENUMERATE, DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS,
    GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW, OpenDesktopW,
    OpenWindowStationW, UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateMutexW, CreateProcessAsUserW, CreateSemaphoreW,
    DETACHED_PROCESS, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetCurrentProcess, GetCurrentThreadId, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, MUTEX_ALL_ACCESS,
    MUTEX_MODIFY_STATE, OpenMutexW, OpenProcessToken, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW, SetThreadToken,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::{command_line, env_block};
use crate::util::errors::CargoResult;

/// What bargo's write grants name: the SID Windows derives for an
/// AppContainer of this name, though no action runs in one. Any SID would
/// do; this one keeps the grants bargo made when they did.
const NAME: &str = "bargo.actions";

/// `RESTRICTED` (S-1-5-12) as a SID's bytes, which restricted tokens hold
/// and the system lets write what everyone may, such as `NUL`.
static RESTRICTED: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 12, 0, 0, 0];

/// The Low mandatory level (S-1-16-4096) as a SID's bytes.
static LOW: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 16, 0, 0x10, 0, 0];

/// `SE_GROUP_INTEGRITY`: a token's integrity level is this group.
const GROUP_INTEGRITY: u32 = 0x20;
/// `SYSTEM_MANDATORY_LABEL_ACE_TYPE`.
const LABEL_ACE: u8 = 0x11;
/// `SYSTEM_MANDATORY_LABEL_NO_WRITE_UP`: lower levels may not write.
const NO_WRITE_UP: u32 = 0x1;

/// The SID an action's token is restricted to for writing, freed on drop.
pub(in crate::compiler::buck) struct Restriction(PSID);

impl Drop for Restriction {
    fn drop(&mut self) {
        // SAFETY: the SID came from `AllocateAndInitializeSid`, whose SIDs
        // are freed with `FreeSid`, and is freed once, here.
        unsafe { FreeSid(self.0) };
    }
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}

/// [`NAME`]'s SID, made as Windows makes a service's (`NT SERVICE\<name>`):
/// S-1-5-80 and the SHA-1 of the upper-case name. Not an AppContainer's
/// (S-1-15-2), which `CreateRestrictedToken` refuses to restrict a token to.
pub(in crate::compiler::buck) fn restriction() -> CargoResult<Restriction> {
    let name: Vec<u8> = NAME
        .to_uppercase()
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let hash = Sha1::digest(&name);
    let part = |i: usize| u32::from_le_bytes(hash[i * 4..i * 4 + 4].try_into().unwrap());
    let nt = SID_IDENTIFIER_AUTHORITY {
        Value: [0, 0, 0, 0, 0, 5],
    };
    let mut sid: PSID = std::ptr::null_mut();
    // SAFETY: `nt` outlives the call; `sid` is written on success, and freed
    // with `FreeSid` as the function requires.
    let made = unsafe {
        AllocateAndInitializeSid(
            &nt,
            6,
            80,
            part(0),
            part(1),
            part(2),
            part(3),
            part(4),
            0,
            0,
            &mut sid,
        )
    };
    if made == 0 {
        let err = std::io::Error::last_os_error();
        return Err(err).context("failed to make bargo's actions' SID");
    }
    Ok(Restriction(sid))
}

/// Where actions keep temporary files (`TMP`, `TEMP`): theirs alone, so
/// the user's own temporary directory is not relabelled Low.
pub(in crate::compiler::buck) fn temp_dir() -> PathBuf {
    std::env::temp_dir().join("bargo-actions")
}

/// The token an action runs with: the user's, at Low integrity, so it may
/// write nothing labelled above Low (most of the user's files) nor reach
/// into the user's other processes, and write-restricted, so it may write
/// only where an ACL also names `restriction` ([`grant`]), `RESTRICTED` or
/// its logon session, which files' ACLs seldom name and Low cannot write.
/// It reads as the user does, and reaches the network.
fn token(restriction: &Restriction) -> CargoResult<OwnedHandle> {
    token_with(restriction, true, true, false)
}

/// [`token`], write-restricted only if `restrict` and Low only if `low`,
/// and restricted to every SID the user's token has too if `same_access`
/// (Chromium's `USER_RESTRICTED_SAME_ACCESS`): the probe compares them.
fn token_with(
    restriction: &Restriction,
    restrict: bool,
    low: bool,
    same_access: bool,
) -> CargoResult<OwnedHandle> {
    let failed = "failed to make a restricted token for an action";
    let access = TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT;
    let mut own: HANDLE = std::ptr::null_mut();
    // SAFETY: this process's own pseudo-handle; `own` receives a new handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut own) } == 0 {
        return Err(std::io::Error::last_os_error()).context(failed);
    }
    // SAFETY: a new handle, owned from here on.
    let own = unsafe { OwnedHandle::from_raw_handle(own) };
    // The logon SID too, as Chromium's sandbox restricts its tokens to it:
    // a session's named objects are made in a directory that grants it,
    // and nothing else this token is restricted to (`rustc_errors`).
    let groups = token_info(&own, TokenGroups).context(failed)?;
    let logon = logon_sid(&groups);
    let user = token_info(&own, TokenUser).context(failed)?;
    // SAFETY: filled by `token_info` with a `TOKEN_USER` whose SID lies in
    // `user`, which outlives every use of it below.
    let user = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let everyone = if same_access {
        group_sids(&groups).into_iter().chain([user]).collect()
    } else {
        Vec::new()
    };
    let sids: Vec<_> = [restriction.0, RESTRICTED.as_ptr().cast_mut().cast()]
        .into_iter()
        .chain(logon)
        .chain(everyone)
        .map(|sid| SID_AND_ATTRIBUTES {
            Sid: sid,
            Attributes: 0,
        })
        .collect();
    let sids = if restrict { sids } else { Vec::new() };
    let flags = if restrict { WRITE_RESTRICTED } else { 0 };
    let count = u32::try_from(sids.len())?;
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `own` is open with TOKEN_DUPLICATE; no SIDs disabled nor
    // privileges deleted; `sids` are valid SIDs that outlive the call, none
    // written; `token` receives a new handle.
    let made = unsafe {
        CreateRestrictedToken(
            own.as_raw_handle(),
            flags,
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            count,
            sids.as_ptr(),
            &mut token,
        )
    };
    if made == 0 {
        let err = std::io::Error::last_os_error();
        return Err(err)
            .context("CreateRestrictedToken refused bargo's SIDs")
            .context(failed);
    }
    // SAFETY: a new handle, owned from here on.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    if !low {
        return Ok(token);
    }
    let label = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES {
            Sid: LOW.as_ptr().cast_mut().cast(),
            Attributes: GROUP_INTEGRITY,
        },
    };
    let size = u32::try_from(std::mem::size_of::<TOKEN_MANDATORY_LABEL>() + LOW.len())?;
    // SAFETY: `token` is a new primary token of ours; `label` is a
    // `TOKEN_MANDATORY_LABEL` naming a valid SID, read only.
    let set = unsafe {
        SetTokenInformation(
            token.as_raw_handle(),
            TokenIntegrityLevel,
            (&raw const label).cast(),
            size,
        )
    };
    if set == 0 {
        let err = std::io::Error::last_os_error();
        return Err(err)
            .context("SetTokenInformation refused the Low level")
            .context(failed);
    }
    if restrict {
        own_objects(&token, restriction).context(failed)?;
    }
    Ok(token)
}

/// Lets `token`'s programs use what they make: a new mutex, semaphore or
/// other named object takes the token's default DACL, which names only the
/// user and the system, so a write-restricted token was refused its own new
/// object (rustc's `rustc_errors` mutex). Its default DACL now also grants
/// `restriction`, as Chromium's sandbox grants its restricted SID.
fn own_objects(token: &OwnedHandle, restriction: &Restriction) -> CargoResult<()> {
    let buffer = token_info(token, TokenDefaultDacl)?;
    // SAFETY: filled by `token_info` with a `TOKEN_DEFAULT_DACL`, read while
    // `buffer` lives.
    let dacl = unsafe { (*buffer.as_ptr().cast::<TOKEN_DEFAULT_DACL>()).DefaultDacl };
    let Some(acl) = merged(dacl, restriction, GENERIC_ALL, NO_INHERITANCE)? else {
        return Ok(());
    };
    let new = TOKEN_DEFAULT_DACL { DefaultDacl: acl.0 };
    let size = u32::try_from(std::mem::size_of::<TOKEN_DEFAULT_DACL>())?;
    // SAFETY: `token` is a new primary token of ours, opened with
    // TOKEN_ADJUST_DEFAULT; `new` names a valid ACL that outlives the call,
    // which copies it.
    let set = unsafe {
        SetTokenInformation(
            token.as_raw_handle(),
            TokenDefaultDacl,
            (&raw const new).cast(),
            size,
        )
    };
    if set == 0 {
        let err = std::io::Error::last_os_error();
        return Err(err).context("SetTokenInformation refused the default DACL");
    }
    Ok(())
}

/// `class` of `token`'s information, as `u64`s for its alignment: the
/// structure first, what it points to after it.
fn token_info(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> CargoResult<Vec<u64>> {
    let mut size = 0;
    // SAFETY: a null buffer asks only for the size, written to `size`; this
    // first call fails by design.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            class,
            std::ptr::null_mut(),
            0,
            &mut size,
        )
    };
    let mut buffer = vec![0_u64; usize::try_from(size)?.div_ceil(8).max(1)];
    let length = u32::try_from(buffer.len() * 8)?;
    // SAFETY: `buffer` has room for `length` bytes, at least the `size`
    // asked for.
    let read = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            class,
            buffer.as_mut_ptr().cast(),
            length,
            &mut size,
        )
    };
    if read == 0 {
        let err = std::io::Error::last_os_error();
        return Err(err).context("GetTokenInformation refused");
    }
    Ok(buffer)
}

/// `SE_GROUP_LOGON_ID`: the group that is the logon session's SID.
const GROUP_LOGON_ID: u32 = 0xC000_0000;

/// The logon session's SID among `groups` (`TokenGroups` from
/// [`token_info`]), pointing into it.
fn logon_sid(groups: &[u64]) -> Option<PSID> {
    let groups: *const TOKEN_GROUPS = groups.as_ptr().cast();
    // SAFETY: `groups` holds a `TOKEN_GROUPS` of `GroupCount` entries, laid
    // out from `Groups`, each naming a SID within the same buffer.
    unsafe {
        let count = usize::try_from((*groups).GroupCount).ok()?;
        let first = (&raw const (*groups).Groups).cast::<SID_AND_ATTRIBUTES>();
        (0..count)
            .map(|i| *first.add(i))
            .find(|group| group.Attributes & GROUP_LOGON_ID == GROUP_LOGON_ID)
            .map(|group| group.Sid)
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

/// `dacl` with `restriction` let do `mask`, `inheritance` saying what beneath
/// inherits it; `None` where an entry already lets it, with that inheritance.
fn merged(
    dacl: *const ACL,
    restriction: &Restriction,
    mask: u32,
    inheritance: u32,
) -> std::io::Result<Option<Local<ACL>>> {
    if !dacl.is_null() && covered(dacl, restriction.0, mask, inheritance, 0) {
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
            ptstrName: restriction.0.cast(),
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

/// Lets `restriction` do `access` beneath `dir`, its existing contents
/// included. Does nothing where an inheritable grant already covers it, as
/// setting one walks the whole tree.
pub(in crate::compiler::buck) fn grant(restriction: &Restriction, dir: &Path) -> CargoResult<()> {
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
    let Some(acl) = merged(dacl, restriction, FILE_ALL_ACCESS, inheritance).with_context(failed)?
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

/// The devices Windows denies every restriction, which `std` needs, and what
/// each needs: `NUL`, which `std` opens for a child's null stdin
/// (microsoft/win32-app-isolation#73, no fix from Microsoft); and the mount
/// manager, which names a file's drive for `fs::canonicalize`, with
/// [`grant_drive_letters`].
pub(in crate::compiler::buck) const DEVICES: &[(&str, u32)] = &[
    (r"\\.\NUL", FILE_GENERIC_READ | FILE_GENERIC_WRITE),
    (r"\\.\MountPointManager", FILE_GENERIC_READ),
];

/// Lets `restriction` use `device` (one of [`DEVICES`]). Only an administrator
/// may change a device's ACL; for anyone else nothing is done, and a
/// confined action that needs it fails. Returns whether the restriction may
/// use it.
pub(in crate::compiler::buck) fn grant_device(
    restriction: &Restriction,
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
    let Some(acl) = merged(dacl, restriction, mask, NO_INHERITANCE).with_context(failed)? else {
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

/// `WINSTA_*` rights, from `GENERIC_READ` and `GENERIC_EXECUTE`'s mapping
/// for a window station: enumerate desktops, read attributes, global atoms,
/// enumerate.
const WINDOW_STATION_USE: u32 = 0x1 | 0x2 | 0x20 | 0x100;

/// Lets `restriction` use this process's window station and desktop, as
/// `user32.dll` must to start in a program: without them `link.exe` fails
/// at once (`0xc0000142`) under a service, as CI runs builds. Both last
/// only as long as the session. A service's window station and desktop
/// carry no label, so read as Medium, which a Low program may not write:
/// both are labelled Low too.
fn reach_desktop(restriction: &Restriction) -> CargoResult<()> {
    // SAFETY: both return this process's and thread's own handles, not to
    // be closed; neither can fail for a process with a desktop.
    let station: HANDLE = unsafe { GetProcessWindowStation() };
    let desktop: HANDLE = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    let desktop_use = DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | DESKTOP_ENUMERATE;
    for (handle, mask) in [(station, WINDOW_STATION_USE), (desktop, desktop_use)] {
        if !handle.is_null() {
            let mask = mask | READ_CONTROL;
            open_to(handle, SE_WINDOW_OBJECT, restriction, mask)
                .context("failed to let bargo's actions use the desktop")?;
        }
    }
    Ok(())
}

/// Lets `restriction` do `mask` to the object `handle` (of `kind`), and
/// labels it Low, so that a Low token may write it.
fn open_to(
    handle: HANDLE,
    kind: SE_OBJECT_TYPE,
    restriction: &Restriction,
    mask: u32,
) -> std::io::Result<()> {
    // SAFETY: `handle` is a live object of `kind`; only the DACL is asked
    // for.
    let (dacl, _descriptor) = dacl(|dacl, descriptor| unsafe {
        GetSecurityInfo(
            handle,
            kind,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null_mut(),
            descriptor,
        )
    })?;
    if let Some(acl) = merged(dacl, restriction, mask, NO_INHERITANCE)? {
        // SAFETY: `handle` is a live object of `kind` and `acl` a valid ACL;
        // only the DACL is set.
        let set = unsafe {
            SetSecurityInfo(
                handle,
                kind,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                acl.0,
                std::ptr::null(),
            )
        };
        if set != 0 {
            return Err(std::io::Error::from_raw_os_error(set.cast_signed()));
        }
    }
    let mut buffer = low_label(NO_INHERITANCE).map_err(std::io::Error::other)?;
    // SAFETY: `handle` is a live object of `kind`, and `buffer` a valid ACL;
    // only the label is set.
    let set = unsafe {
        SetSecurityInfo(
            handle,
            kind,
            LABEL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
            buffer.as_mut_ptr().cast(),
        )
    };
    match set {
        0 => Ok(()),
        err => Err(std::io::Error::from_raw_os_error(err.cast_signed())),
    }
}

/// Whether `acl` already has an entry of `ace_type` for `sid` with all of
/// `mask`, inherited as `inheritance` asks: an allow entry (type 0) in a
/// DACL, or a mandatory label ([`LABEL_ACE`]) in a SACL.
fn covered(acl: *const ACL, sid: PSID, mask: u32, inheritance: u32, ace_type: u8) -> bool {
    let inherits =
        u8::try_from(inheritance & (OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE)).unwrap_or(0);
    let mut size = ACL_SIZE_INFORMATION::default();
    let size_of = u32::try_from(std::mem::size_of::<ACL_SIZE_INFORMATION>()).unwrap_or(0);
    // SAFETY: `acl` is a valid ACL and `size` is the structure
    // `AclSizeInformation` writes.
    let ok = unsafe { GetAclInformation(acl, (&raw mut size).cast(), size_of, AclSizeInformation) };
    if ok == 0 {
        return false;
    }
    (0..size.AceCount).any(|index| {
        let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `index` is below the ACL's count; `ace` then points to an
        // entry inside `acl`, starting with its header, which is read only
        // while `acl` lives. An allow entry and a mandatory label share
        // `ACCESS_ALLOWED_ACE`'s layout, whose SID starts at `SidStart`.
        unsafe {
            if GetAce(acl, index, &mut ace) == 0 {
                return false;
            }
            let header = &*ace.cast::<ACE_HEADER>();
            if header.AceType != ace_type || header.AceFlags & inherits != inherits {
                return false;
            }
            let entry = ace.cast::<ACCESS_ALLOWED_ACE>();
            (*entry).Mask & mask == mask && EqualSid((&raw mut (*entry).SidStart).cast(), sid) != 0
        }
    })
}

/// A SACL of one entry, labelling an object Low with `flags`' inheritance,
/// as `u64`s for the ACL's alignment.
fn low_label(flags: u32) -> CargoResult<Vec<u64>> {
    // An ACL's header, then one label entry: its own header and mask, then
    // the SID.
    let size = std::mem::size_of::<ACL>() + 8 + LOW.len();
    let mut buffer = vec![0_u64; size.div_ceil(8)];
    let label: *mut ACL = buffer.as_mut_ptr().cast();
    let size = u32::try_from(buffer.len() * 8)?;
    let low: PSID = LOW.as_ptr().cast_mut().cast();
    // SAFETY: `label` has `size` bytes, room for the one entry added; `low`
    // is a valid SID, read only.
    let made = unsafe {
        InitializeAcl(label, size, ACL_REVISION) != 0
            && AddMandatoryAce(label, ACL_REVISION, flags, NO_WRITE_UP, low) != 0
    };
    if !made {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(buffer)
}

/// Labels `dir` and all beneath it Low, actions' level, so that they may
/// write there: Windows lets nothing write above its own level. Does
/// nothing where it already is, as setting it walks the whole tree.
pub(in crate::compiler::buck) fn label_low(dir: &Path) -> CargoResult<()> {
    let failed = || format!("failed to let bargo's actions write `{}`", dir.display());
    let name = wide(dir.as_os_str());
    let low: PSID = LOW.as_ptr().cast_mut().cast();
    let inheritance = SUB_CONTAINERS_AND_OBJECTS_INHERIT;
    // SAFETY: `name` is NUL-terminated; only the label is asked for, which
    // lies in the SACL.
    let (sacl, _descriptor) = dacl(|sacl, descriptor| unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            LABEL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            sacl,
            descriptor,
        )
    })
    .with_context(failed)?;
    if !sacl.is_null() && covered(sacl, low, NO_WRITE_UP, inheritance, LABEL_ACE) {
        return Ok(());
    }
    let mut buffer = low_label(OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE).with_context(failed)?;
    let label: *mut ACL = buffer.as_mut_ptr().cast();
    // SAFETY: `name` is NUL-terminated and `label` a valid ACL; only the
    // label is set.
    let set = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            LABEL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
            label,
        )
    };
    if set != 0 {
        return Err(std::io::Error::from_raw_os_error(set.cast_signed())).with_context(failed);
    }
    Ok(())
}

/// This process's user's SID, as a string.
fn user_sid() -> CargoResult<String> {
    let mut own: HANDLE = std::ptr::null_mut();
    // SAFETY: this process's own pseudo-handle; `own` receives a new handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut own) } == 0 {
        return Err(std::io::Error::last_os_error()).context("failed to read bargo's token");
    }
    // SAFETY: a new handle, owned from here on.
    let own = unsafe { OwnedHandle::from_raw_handle(own) };
    let info = token_info(&own, TokenUser)?;
    // SAFETY: filled by `token_info` with a `TOKEN_USER` whose SID lies in
    // `info`, read while it lives.
    let sid = unsafe { (*info.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    sid_string(sid).context("failed to name bargo's user")
}

/// `sid` as a string (`S-1-5-...`).
fn sid_string(sid: PSID) -> Option<String> {
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` is a valid SID; `text` receives a string from
    // `LocalAlloc`, freed by `Local`.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return None;
    }
    let _text = Local(text);
    Some(wide_string(text))
}

/// A named object `create` makes, with `attributes` that let actions use it:
/// the owner, the user, and `RESTRICTED`, which an action's token is
/// restricted to, may do all; labelled Low, so a Low token may write it.
fn shared(create: impl FnOnce(*const SECURITY_ATTRIBUTES) -> HANDLE) -> CargoResult<OwnedHandle> {
    // The user by name, not `OWNER RIGHTS` (OW): with that, a write-restricted
    // token was refused even SYNCHRONIZE on such an object.
    let user = user_sid()?;
    shared_as(
        &format!("D:(A;;GA;;;{user})(A;;GA;;;RC)S:(ML;;NW;;;LW)"),
        create,
    )
}

/// [`shared`] with the descriptor `sddl`.
fn shared_as(
    sddl: &str,
    create: impl FnOnce(*const SECURITY_ATTRIBUTES) -> HANDLE,
) -> CargoResult<OwnedHandle> {
    let sddl = wide(OsStr::new(sddl));
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated; `descriptor` receives memory from
    // `LocalAlloc`, freed by `Local` below; the size is not asked for.
    let parsed = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    if parsed == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let _descriptor = Local(descriptor);
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>())?,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let handle = create(&attributes);
    if handle.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: a new handle, owned from here on.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// The mutex every rustc takes to print its errors whole, made or opened
/// for the build and opened to `restriction`, so that confined rustcs may
/// take it: one made by any rustc outside bargo's actions names only the
/// user and the system, and a write-restricted token may not even open it
/// (`failed to create global mutex named rustc_errors`). Hold it until the
/// build ends.
pub(in crate::compiler::buck) fn rustc_errors(
    restriction: &Restriction,
) -> CargoResult<OwnedHandle> {
    let failed = "failed to let bargo's actions take rustc's error mutex";
    let name = wide(OsStr::new("rustc_errors"));
    // SAFETY: `attributes` and the descriptor it names outlive the call;
    // `name` is NUL-terminated.
    let mutex = shared(|attributes| unsafe { CreateMutexW(attributes, 0, name.as_ptr()) })
        .context(failed)?;
    open_to(
        mutex.as_raw_handle(),
        SE_KERNEL_OBJECT,
        restriction,
        MUTEX_ALL_ACCESS,
    )
    .context(failed)?;
    Ok(mutex)
}

/// A jobserver for one action: a named semaphore its Low, write-restricted
/// token may use. Without one rustc makes its own, which such a token may
/// not create (`failed to create jobserver: Access is denied`). Lives as
/// long as this value.
pub(in crate::compiler::buck) struct Jobs {
    _semaphore: OwnedHandle,
    name: String,
}

impl Jobs {
    /// `tokens` jobs beyond the one each process holds implicitly.
    pub(in crate::compiler::buck) fn new(tokens: u32) -> CargoResult<Jobs> {
        static MADE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let made = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("bargo-jobs-{}-{made}", std::process::id());
        let tokens = i32::try_from(tokens)?;
        let wide_name = wide(OsStr::new(&name));
        // SAFETY: `attributes` and the descriptor it names outlive the call;
        // `wide_name` is NUL-terminated.
        let semaphore = shared(|attributes| unsafe {
            CreateSemaphoreW(attributes, tokens, tokens, wide_name.as_ptr())
        })
        .context("failed to make a jobserver for an action")?;
        Ok(Jobs {
            _semaphore: semaphore,
            name,
        })
    }

    /// `CARGO_MAKEFLAGS` naming it, as cargo's does on Windows.
    pub(in crate::compiler::buck) fn makeflags(&self) -> String {
        format!("-j --jobserver-fds={0} --jobserver-auth={0}", self.name)
    }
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

/// Runs `cmd` in `restriction`, as `cmd.output()` would outside it: stdin
/// from `NUL`, stdout and stderr collected.
pub(in crate::compiler::buck) fn output(
    restriction: &Restriction,
    cmd: &Command,
) -> CargoResult<Output> {
    reach_desktop(restriction)?;
    output_as(&token(restriction)?, cmd)
}

/// [`output`], with `token`.
fn output_as(token: &OwnedHandle, cmd: &Command) -> CargoResult<Output> {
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

    let mut size = 0;
    // SAFETY: a null list asks only for the size, written to `size`; this
    // first call fails by design.
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
    // `u64`s, for the list's alignment.
    let mut buffer = vec![0_u64; size.div_ceil(8)];
    let list: LPPROC_THREAD_ATTRIBUTE_LIST = buffer.as_mut_ptr().cast();
    // SAFETY: `list` has the `size` bytes the first call asked for.
    if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) } == 0 {
        return Err(std::io::Error::last_os_error()).context("failed to start a confined action");
    }
    let started = start(list, token, &handles, &mut line, &mut env, cwd.as_deref());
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

/// Starts the program with `token`, handing it only `handles`, through the
/// attribute `list`: stdin, stdout, stderr. Returns its process.
fn start(
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    token: &OwnedHandle,
    handles: &[HANDLE; 3],
    line: &mut [u16],
    env: &mut [u16],
    cwd: Option<&[u16]>,
) -> CargoResult<OwnedHandle> {
    let set = |attribute: u32, value: *const core::ffi::c_void, size: usize| {
        let attribute = usize::try_from(attribute)?;
        // SAFETY: `list` is initialised for one attribute; `value` points
        // to `size` bytes that outlive `CreateProcessAsUserW` below.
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
    // SAFETY: `token` is a primary token restricted from this process's
    // own, which needs no privilege to assign; `line` and `env` are
    // NUL-terminated and writable as the call needs; `cwd`, when given, is
    // NUL-terminated; `info` is a complete `STARTUPINFOEXW` whose attribute
    // list is initialised and set; the handles it names are inheritable and
    // open.
    let created = unsafe {
        CreateProcessAsUserW(
            token.as_raw_handle(),
            std::ptr::null(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | DETACHED_PROCESS,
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

/// The hidden subcommand [`probe`] answers to.
pub(in crate::compiler::buck) const PROBE: &str = "__bargo-probe";

/// A diagnostic, run confined after a confined action fails: which named
/// objects its token may make and open, printed one per line. What Windows
/// refuses there is otherwise known only from the tool's own message.
pub(in crate::compiler::buck) fn probe() -> CargoResult<i32> {
    std::io::Write::write_all(&mut std::io::stderr(), probe_lines().as_bytes())?;
    Ok(0)
}

/// What this thread's token may make and open, one line each.
fn probe_lines() -> String {
    let mut lines = String::new();
    let mut try_handle = |what: &str, handle: HANDLE| {
        // SAFETY: reads this thread's last error, nothing more.
        let code = unsafe { GetLastError() };
        if handle.is_null() {
            lines.push_str(&format!("  {what}: refused, error {code}\n"));
        } else {
            lines.push_str(&format!("  {what}: ok (last error {code})\n"));
            // SAFETY: a new handle of ours, closed once.
            unsafe { CloseHandle(handle) };
        }
    };
    let shared = wide(OsStr::new("rustc_errors"));
    for (name, access) in [
        ("SYNCHRONIZE", SYNCHRONIZE),
        ("MUTEX_MODIFY_STATE", MUTEX_MODIFY_STATE),
        ("READ_CONTROL", READ_CONTROL),
        ("WRITE_DAC", WRITE_DAC),
        ("WRITE_OWNER", WRITE_OWNER),
        ("DELETE", DELETE),
        ("MUTEX_ALL_ACCESS", MUTEX_ALL_ACCESS),
    ] {
        // SAFETY: `shared` is NUL-terminated.
        let handle = unsafe { OpenMutexW(access, 0, shared.as_ptr()) };
        try_handle(&format!("open rustc_errors {name}"), handle);
    }
    // SAFETY: no attributes; `shared` is NUL-terminated.
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, shared.as_ptr()) };
    try_handle("create rustc_errors", handle);
    // SAFETY: no attributes, no name.
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, std::ptr::null()) };
    try_handle("create unnamed mutex", handle);
    let own = wide(OsStr::new(&format!("bargo-own-{}", std::process::id())));
    // SAFETY: no attributes; `own` is NUL-terminated.
    let made = unsafe { CreateMutexW(std::ptr::null(), 0, own.as_ptr()) };
    // SAFETY: `own` is NUL-terminated.
    let opened = unsafe { OpenMutexW(SYNCHRONIZE, 0, own.as_ptr()) };
    try_handle("open a mutex this token made", opened);
    try_handle("make that mutex", made);
    for name in ["bargo-probe", r"Local\bargo-probe", r"Global\bargo-probe"] {
        let name_w = wide(OsStr::new(&format!("{name}-{}", std::process::id())));
        // SAFETY: no attributes; `name_w` is NUL-terminated.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name_w.as_ptr()) };
        try_handle(&format!("create mutex {name}"), handle);
    }
    lines
}

/// What [`probe`] finds under each of the tokens an action could run with,
/// tried on a thread impersonating it, for a failed action's stderr: a
/// confined program that loads `user32.dll`, as bargo does, cannot even
/// start (`0xc0000142`).
#[expect(
    clippy::disallowed_methods,
    reason = "a diagnostic, run in the action wrapper, which has no `GlobalContext`"
)]
pub(in crate::compiler::buck) fn probe_report(restriction: &Restriction) -> Vec<u8> {
    let mut report = String::from("\nbargo's probe of the action's token:\n");
    let session = (|| -> CargoResult<u32> {
        let mut own: HANDLE = std::ptr::null_mut();
        // SAFETY: this process's own pseudo-handle; `own` receives a new handle.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut own) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: a new handle, owned from here on.
        let own = unsafe { OwnedHandle::from_raw_handle(own) };
        let info = token_info(&own, TokenSessionId)?;
        Ok(u32::try_from(info[0] & 0xffff_ffff)?)
    })();
    report.push_str(&format!("session: {session:?}\n"));
    report.push_str(&format!("rustc_errors: {}\n", described("rustc_errors")));
    // SAFETY: both return this process's and thread's own handles, not to
    // be closed.
    let station: HANDLE = unsafe { GetProcessWindowStation() };
    let desktop: HANDLE = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    let names = (window_name(station), window_name(desktop));
    let described_station = described_handle(station, SE_WINDOW_OBJECT);
    let described_desktop = described_handle(desktop, SE_WINDOW_OBJECT);
    report.push_str(&format!("station {}: {described_station}\n", names.0));
    report.push_str(&format!("desktop {}: {described_desktop}\n", names.1));
    if let Ok(token) = token(restriction) {
        for (class, name) in [
            (TokenRestrictedSids, "restricted to"),
            (TokenGroups, "groups"),
        ] {
            let sids = token_info(&token, class).map(|info| sid_strings(&info));
            report.push_str(&format!("action token {name}: {sids:?}\n"));
        }
    }
    // Mutexes with each descriptor, held while every token tries them.
    let user = user_sid().unwrap_or_default();
    let mut held = Vec::new();
    let mut tried = Vec::new();
    for (key, sddl) in [
        ("OW", "D:(A;;GA;;;OW)(A;;GA;;;RC)S:(ML;;NW;;;LW)".to_owned()),
        (
            "user",
            format!("D:(A;;GA;;;{user})(A;;GA;;;RC)S:(ML;;NW;;;LW)"),
        ),
        (
            "everyone",
            "D:(A;;GA;;;WD)(A;;GA;;;RC)S:(ML;;NW;;;LW)".to_owned(),
        ),
        ("unlabelled", format!("D:(A;;GA;;;{user})(A;;GA;;;RC)")),
        ("null DACL", "D:NO_ACCESS_CONTROLS:(ML;;NW;;;LW)".to_owned()),
    ] {
        let name = format!("bargo-sd-{}-{}", key.replace(' ', "-"), std::process::id());
        let wide_name = wide(OsStr::new(&name));
        // SAFETY: `attributes` and its descriptor outlive the call; the name
        // is NUL-terminated.
        let made = shared_as(&sddl, |attributes| unsafe {
            CreateMutexW(attributes, 0, wide_name.as_ptr())
        });
        match made {
            Ok(handle) => {
                held.push(handle);
                tried.push((key, name));
            }
            Err(err) => report.push_str(&format!("could not make the {key} mutex: {err:#}\n")),
        }
    }
    let system =
        std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    let mut programs = vec![
        Command::new(system.join(r"System32\cmd.exe")),
        Command::new(system.join(r"System32\whoami.exe")),
    ];
    programs[0].args(["/c", "ver"]);
    programs[1].arg("/groups");
    if let Ok(bargo) = std::env::current_exe() {
        let mut command = Command::new(bargo);
        command.arg("--version");
        programs.push(command);
    }
    if let Some(link) = std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("link.exe"))
        .find(|link| link.is_file())
    {
        programs.push(Command::new(link));
    }
    for (name, restrict, low, same_access) in [
        ("Low, write-restricted", true, true, false),
        ("write-restricted", true, false, false),
        ("Low", false, true, false),
        ("Low, write-restricted, same access", true, true, true),
        ("write-restricted, same access", true, false, true),
    ] {
        report.push_str(&format!("as {name}:\n"));
        let token = match token_with(restriction, restrict, low, same_access) {
            Ok(token) => token,
            Err(err) => {
                report.push_str(&format!("  no token: {err:#}\n"));
                continue;
            }
        };
        if !same_access {
            match impersonating(&token, &tried, &names) {
                Ok(lines) => report.push_str(&lines),
                Err(err) => report.push_str(&format!("  could not impersonate: {err:#}\n")),
            }
        }
        for program in &programs {
            let shown = program.get_program().to_string_lossy().into_owned();
            let ran = match output_as(&token, program) {
                Ok(out) => {
                    let code = out.status.code().unwrap_or(-1).cast_unsigned();
                    let text = String::from_utf8_lossy(&out.stdout);
                    let first = text.lines().find(|line| !line.trim().is_empty());
                    format!("exit {code:#x}: {}", first.unwrap_or("").trim())
                }
                Err(err) => format!("not started: {err:#}"),
            };
            report.push_str(&format!("  run {shown}: {ran}\n"));
        }
    }
    drop(held);
    report.into_bytes()
}

/// The mutex `name`'s owner, group, DACL and label, as SDDL, or why not.
fn described(name: &str) -> String {
    let name = wide(OsStr::new(name));
    // SAFETY: `name` is NUL-terminated; a null result is an error.
    let handle = unsafe { OpenMutexW(READ_CONTROL, 0, name.as_ptr()) };
    if handle.is_null() {
        return format!("not opened: {}", std::io::Error::last_os_error());
    }
    // SAFETY: a new handle, owned from here on.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    described_handle(handle.as_raw_handle(), SE_KERNEL_OBJECT)
}

/// The object `handle`'s (of `kind`) owner, group, DACL and label, as
/// SDDL, or why not.
fn described_handle(handle: HANDLE, kind: SE_OBJECT_TYPE) -> String {
    let what = OWNER_SECURITY_INFORMATION
        | GROUP_SECURITY_INFORMATION
        | DACL_SECURITY_INFORMATION
        | LABEL_SECURITY_INFORMATION;
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `handle` is a live object of `kind` open for READ_CONTROL; the
    // descriptor is allocated with `LocalAlloc`, freed by `Local`.
    let read = unsafe {
        GetSecurityInfo(
            handle,
            kind,
            what,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if read != 0 {
        return format!(
            "not read: {}",
            std::io::Error::from_raw_os_error(read.cast_signed())
        );
    }
    let _descriptor = Local(descriptor);
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: `descriptor` is valid; `text` receives a NUL-terminated string
    // from `LocalAlloc`, freed by `Local`; its length is not asked for.
    let made = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            what,
            &mut text,
            std::ptr::null_mut(),
        )
    };
    if made == 0 {
        return format!("not described: {}", std::io::Error::last_os_error());
    }
    let _text = Local(text);
    wide_string(text)
}

/// The window station's or desktop's name, or why not.
fn window_name(handle: HANDLE) -> String {
    let mut name = [0_u16; 256];
    let mut needed = 0;
    let size = u32::try_from(std::mem::size_of_val(&name)).unwrap_or(0);
    // SAFETY: `handle` is a live window object; `name` has `size` bytes.
    let read = unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size,
            &mut needed,
        )
    };
    if read == 0 {
        return format!("? ({})", std::io::Error::last_os_error());
    }
    wide_string(name.as_ptr())
}

/// The NUL-terminated wide string at `text`.
fn wide_string(text: *const u16) -> String {
    // SAFETY: `text` is a live NUL-terminated string; read up to the NUL.
    let units = unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        std::slice::from_raw_parts(text, len)
    };
    String::from_utf16_lossy(units)
}

/// The SIDs in `info`, a `TOKEN_GROUPS` from [`token_info`], as strings
/// with their attributes.
fn sid_strings(info: &[u64]) -> Vec<String> {
    let groups: *const TOKEN_GROUPS = info.as_ptr().cast();
    // SAFETY: `info` holds a `TOKEN_GROUPS` of `GroupCount` entries laid out
    // from `Groups`, each naming a SID within the same buffer.
    let entries: Vec<SID_AND_ATTRIBUTES> = unsafe {
        let count = usize::try_from((*groups).GroupCount).unwrap_or(0);
        let first = (&raw const (*groups).Groups).cast::<SID_AND_ATTRIBUTES>();
        (0..count).map(|i| *first.add(i)).collect()
    };
    entries
        .into_iter()
        .map(|entry| {
            let sid = sid_string(entry.Sid).unwrap_or_else(|| "?".to_owned());
            format!("{sid}:{:#x}", entry.Attributes)
        })
        .collect()
}

/// The enabled, non-integrity SIDs in `groups`, a `TOKEN_GROUPS` from
/// [`token_info`]; they point into `groups`.
fn group_sids(groups: &[u64]) -> Vec<PSID> {
    let groups: *const TOKEN_GROUPS = groups.as_ptr().cast();
    // SAFETY: `groups` holds a `TOKEN_GROUPS` of `GroupCount` entries laid
    // out from `Groups`.
    let entries: Vec<SID_AND_ATTRIBUTES> = unsafe {
        let count = usize::try_from((*groups).GroupCount).unwrap_or(0);
        let first = (&raw const (*groups).Groups).cast::<SID_AND_ATTRIBUTES>();
        (0..count).map(|i| *first.add(i)).collect()
    };
    // SE_GROUP_ENABLED, and not SE_GROUP_INTEGRITY.
    entries
        .into_iter()
        .filter(|entry| entry.Attributes & 0x4 != 0 && entry.Attributes & 0x20 == 0)
        .map(|entry| entry.Sid)
        .collect()
}

/// [`probe`]'s lines, from a new thread impersonating `token`.
fn impersonating(
    token: &OwnedHandle,
    tried: &[(&str, String)],
    names: &(String, String),
) -> CargoResult<String> {
    let names = names.clone();
    let tried: Vec<(String, String)> = tried
        .iter()
        .map(|(key, name)| ((*key).to_owned(), name.clone()))
        .collect();
    let mut copy: HANDLE = std::ptr::null_mut();
    // SAFETY: `token` is a primary token of ours; `copy` receives a new
    // impersonation token.
    let made = unsafe {
        DuplicateTokenEx(
            token.as_raw_handle(),
            TOKEN_IMPERSONATE | TOKEN_QUERY,
            std::ptr::null(),
            SecurityImpersonation,
            TokenImpersonation,
            &mut copy,
        )
    };
    if made == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: a new handle, owned from here on.
    let copy = unsafe { OwnedHandle::from_raw_handle(copy) };
    std::thread::spawn(move || -> CargoResult<String> {
        // SAFETY: sets only this new thread's token, to a live impersonation
        // token; the thread ends after the probe, taking it with it.
        if unsafe { SetThreadToken(std::ptr::null(), copy.as_raw_handle()) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut lines = probe_lines();
        for (key, name) in tried {
            let name = wide(OsStr::new(&name));
            // SAFETY: `name` is NUL-terminated.
            let handle = unsafe { OpenMutexW(SYNCHRONIZE, 0, name.as_ptr()) };
            let opened = if handle.is_null() {
                format!("refused, {}", std::io::Error::last_os_error())
            } else {
                // SAFETY: a new handle of ours, closed once.
                unsafe { CloseHandle(handle) };
                "ok".to_owned()
            };
            lines.push_str(&format!("  open the {key} mutex SYNCHRONIZE: {opened}\n"));
        }
        let station = wide(OsStr::new(&names.0));
        for (what, access) in [
            ("READ_CONTROL", READ_CONTROL),
            ("use", WINDOW_STATION_USE),
            ("all", 0x37F),
        ] {
            // SAFETY: `station` is NUL-terminated; a null result is an error.
            let opened = unsafe { OpenWindowStationW(station.as_ptr(), 0, access) };
            let result = if opened.is_null() {
                format!("refused, {}", std::io::Error::last_os_error())
            } else {
                // SAFETY: a new handle of ours, closed once.
                unsafe { CloseWindowStation(opened) };
                "ok".to_owned()
            };
            lines.push_str(&format!("  open the station {what}: {result}\n"));
        }
        let desktop = wide(OsStr::new(&names.1));
        for (what, access) in [
            ("READ_CONTROL", READ_CONTROL),
            (
                "read+write objects",
                DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS,
            ),
            ("all", 0x1FF),
        ] {
            // SAFETY: `desktop` is NUL-terminated; a null result is an error.
            let opened = unsafe { OpenDesktopW(desktop.as_ptr(), 0, 0, access) };
            let result = if opened.is_null() {
                format!("refused, {}", std::io::Error::last_os_error())
            } else {
                // SAFETY: a new handle of ours, closed once.
                unsafe { CloseDesktop(opened) };
                "ok".to_owned()
            };
            lines.push_str(&format!("  open the desktop {what}: {result}\n"));
        }
        Ok(lines)
    })
    .join()
    .map_err(|_| anyhow::format_err!("the probe panicked"))?
}
