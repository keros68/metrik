use anyhow::{anyhow, bail, Result};
use std::borrow::Cow;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Win32 `ERROR_UNTRUSTED_MOUNT_POINT`: Windows 11 启用 RedirectionGuard
/// （如 `msiexec.exe` 拉起的更新后进程）时，遍历非管理员创建的 NTFS 目录联接会返回此码。
pub(crate) const ERROR_UNTRUSTED_MOUNT_POINT: i32 = 448;

pub(crate) fn is_untrusted_mount_point(error: &std::io::Error) -> bool {
    cfg!(windows) && error.raw_os_error() == Some(ERROR_UNTRUSTED_MOUNT_POINT)
}

/// 当前进程是否启用了 Windows RedirectionGuard（`ProcessRedirectionTrustPolicy`）。
/// MSI 自动更新由 `msiexec.exe` 拉起新进程时会继承该策略（tauri#16642），且进程内无法关闭。
#[cfg(windows)]
pub(crate) fn redirection_trust_enforced() -> bool {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetProcessMitigationPolicy, ProcessRedirectionTrustPolicy,
    };

    // PROCESS_MITIGATION_REDIRECTION_TRUST_POLICY 底层是单个 DWORD，bit 0 为 EnforceRedirectionTrust。
    let mut flags: u32 = 0;
    let ok = unsafe {
        GetProcessMitigationPolicy(
            GetCurrentProcess(),
            ProcessRedirectionTrustPolicy,
            (&mut flags as *mut u32).cast::<std::ffi::c_void>(),
            std::mem::size_of::<u32>(),
        )
        .is_ok()
    };
    ok && (flags & 1) != 0
}

#[cfg(not(windows))]
pub(crate) fn redirection_trust_enforced() -> bool {
    false
}

/// 剥离 `read_link` 在 Windows 上返回的 `\\?\X:\...` 或 `\\?\UNC\...` 逐字前缀，
/// 将 NT 原生卷前缀 `\??\Volume{...}\` 转为 Win32 `\\?\Volume{...}\`，避免 SQLite 等底层 API 误判。
#[cfg(any(windows, test))]
fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some(rest) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\??\UNC\"))
    {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\??\Volume{") {
        return PathBuf::from(format!(r"\\?\Volume{{{rest}"));
    }
    if let Some(rest) = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix(r"\??\"))
    {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

/// 校验已打开的重解析点句柄是否归当前进程用户或本机管理员（`Administrators`/`SYSTEM`）所有。
/// 调用方将 `FSCTL_GET_REPARSE_POINT` 目标读取与本校验绑定在同一内核句柄上，避免按路径二次打开的竞态。
#[cfg(windows)]
fn handle_owned_by_current_user_or_admin(handle: windows::Win32::Foundation::HANDLE) -> bool {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        EqualSid, GetKernelObjectSecurity, GetSecurityDescriptorOwner, GetTokenInformation,
        IsWellKnownSid, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
        OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    let mut sd_len = 0u32;
    let _ = unsafe {
        GetKernelObjectSecurity(handle, OWNER_SECURITY_INFORMATION.0, None, 0, &mut sd_len)
    };
    if sd_len == 0 {
        return false;
    }
    let mut sd_buf = vec![0u64; (sd_len as usize).div_ceil(8)];
    let sd_ptr = PSECURITY_DESCRIPTOR(sd_buf.as_mut_ptr().cast());
    if unsafe {
        GetKernelObjectSecurity(
            handle,
            OWNER_SECURITY_INFORMATION.0,
            Some(sd_ptr),
            sd_len,
            &mut sd_len,
        )
    }
    .is_err()
    {
        return false;
    }

    let mut owner_sid = PSID::default();
    let mut owner_defaulted = BOOL::default();
    if unsafe { GetSecurityDescriptorOwner(sd_ptr, &mut owner_sid, &mut owner_defaulted) }.is_err()
        || owner_sid.is_invalid()
    {
        return false;
    }

    if unsafe {
        IsWellKnownSid(owner_sid, WinBuiltinAdministratorsSid).as_bool()
            || IsWellKnownSid(owner_sid, WinLocalSystemSid).as_bool()
    } {
        return true;
    }

    let mut raw_token = HANDLE::default();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) }.is_err() {
        return false;
    }
    let token = OwnedHandle(raw_token);
    let mut token_len = 0u32;
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut token_len) };
    if token_len == 0 {
        return false;
    }
    let mut token_buf = vec![0u64; (token_len as usize).div_ceil(8)];
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(token_buf.as_mut_ptr().cast()),
            token_len,
            &mut token_len,
        )
    }
    .is_err()
    {
        return false;
    }
    let current_user_sid = unsafe { (*(token_buf.as_ptr().cast::<TOKEN_USER>())).User.Sid };
    !current_user_sid.is_invalid() && unsafe { EqualSid(owner_sid, current_user_sid) }.is_ok()
}

#[cfg(all(windows, test))]
fn reparse_point_owned_by_current_user_or_admin(reparse_point: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;

    const READ_CONTROL_ACCESS: u32 = 0x0002_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    let Ok(file) = OpenOptions::new()
        .access_mode(READ_CONTROL_ACCESS)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(reparse_point)
    else {
        return false;
    };
    handle_owned_by_current_user_or_admin(HANDLE(file.as_raw_handle()))
}

#[cfg(windows)]
enum ReparseComponent {
    Missing,
    Skip,
    Redirect(PathBuf),
    Reject,
}

/// 在同一 `FILE_FLAG_OPEN_REPARSE_POINT` 内核句柄上读取重解析标签、跳转目标与所有者 SID。
#[cfg(windows)]
fn inspect_reparse_component(
    prefix: &Path,
    check_owner: Option<&dyn Fn(windows::Win32::Foundation::HANDLE) -> bool>,
) -> ReparseComponent {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;

    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            h_device: *mut std::ffi::c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *const std::ffi::c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut std::ffi::c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const READ_CONTROL_ACCESS: u32 = 0x0002_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FSCTL_GET_REPARSE_POINT: u32 = 0x0009_00A8;
    const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;
    const ERROR_NOT_A_REPARSE_POINT: i32 = 4390;
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
    const SYMLINK_FLAG_RELATIVE: u32 = 0x0000_0001;

    let meta = match fs::symlink_metadata(prefix) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ReparseComponent::Missing
        }
        Err(_) => return ReparseComponent::Reject,
    };
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return ReparseComponent::Skip;
    }

    let Ok(file) = OpenOptions::new()
        .access_mode(if check_owner.is_some() {
            READ_CONTROL_ACCESS
        } else {
            0
        })
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(prefix)
    else {
        return ReparseComponent::Reject;
    };

    let mut raw_buf = vec![0u64; MAXIMUM_REPARSE_DATA_BUFFER_SIZE / 8];
    let mut bytes_returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_GET_REPARSE_POINT,
            std::ptr::null(),
            0,
            raw_buf.as_mut_ptr().cast(),
            MAXIMUM_REPARSE_DATA_BUFFER_SIZE as u32,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return if std::io::Error::last_os_error().raw_os_error() == Some(ERROR_NOT_A_REPARSE_POINT)
        {
            ReparseComponent::Skip
        } else {
            ReparseComponent::Reject
        };
    }

    let bytes = unsafe {
        std::slice::from_raw_parts(
            raw_buf.as_ptr().cast::<u8>(),
            (bytes_returned as usize).min(MAXIMUM_REPARSE_DATA_BUFFER_SIZE),
        )
    };
    if bytes.len() < 8 {
        return ReparseComponent::Reject;
    }
    let reparse_tag = u32::from_ne_bytes(bytes[0..4].try_into().unwrap());
    let reparse_data_len = u16::from_ne_bytes(bytes[4..6].try_into().unwrap()) as usize;
    let Some(payload_end) = 8usize
        .checked_add(reparse_data_len)
        .filter(|&end| end <= bytes.len())
    else {
        return ReparseComponent::Reject;
    };

    // OneDrive 云占位符（IO_REPARSE_TAG_CLOUD）等非路径跳转重解析标签无需改写路径，也不拦所有权。
    let (path_buf_start, is_relative) = match reparse_tag {
        IO_REPARSE_TAG_MOUNT_POINT => {
            if payload_end < 16 {
                return ReparseComponent::Reject;
            }
            (16usize, false)
        }
        IO_REPARSE_TAG_SYMLINK => {
            if payload_end < 20 {
                return ReparseComponent::Reject;
            }
            let flags = u32::from_ne_bytes(bytes[16..20].try_into().unwrap());
            (20usize, (flags & SYMLINK_FLAG_RELATIVE) != 0)
        }
        _ => return ReparseComponent::Skip,
    };

    if let Some(allow) = check_owner {
        if !allow(HANDLE(file.as_raw_handle())) {
            return ReparseComponent::Reject;
        }
    }

    let sub_offset = u16::from_ne_bytes(bytes[8..10].try_into().unwrap()) as usize;
    let sub_len = u16::from_ne_bytes(bytes[10..12].try_into().unwrap()) as usize;
    if (sub_offset & 1) != 0 || (sub_len & 1) != 0 {
        return ReparseComponent::Reject;
    }
    let Some(sub_start) = path_buf_start.checked_add(sub_offset) else {
        return ReparseComponent::Reject;
    };
    let Some(sub_end) = sub_start
        .checked_add(sub_len)
        .filter(|&end| end <= payload_end)
    else {
        return ReparseComponent::Reject;
    };
    let wide: Vec<u16> = bytes[sub_start..sub_end]
        .chunks_exact(2)
        .map(|pair| u16::from_ne_bytes([pair[0], pair[1]]))
        .collect();
    let raw_target = PathBuf::from(OsString::from_wide(&wide));
    if raw_target.as_os_str().is_empty() {
        return ReparseComponent::Reject;
    }
    let target = if is_relative {
        raw_target
    } else {
        strip_windows_verbatim_prefix(&raw_target)
    };
    let resolved = if is_relative {
        prefix
            .parent()
            .map(|parent| parent.join(&target))
            .unwrap_or(target)
    } else {
        target
    };
    ReparseComponent::Redirect(resolved)
}

/// 逐段读取符号链接与 NTFS 目录联接（`FILE_FLAG_OPEN_REPARSE_POINT`），不触发内核遍历。
#[cfg(windows)]
pub(crate) fn resolve_reparse_points(path: &Path) -> PathBuf {
    resolve_reparse_points_checked(path, None).unwrap_or_else(|| path.to_path_buf())
}

/// 仅当链路上每一跳重解析点都读取成功且满足 `check_owner` 时才返回完全解析后的物理路径；
/// 任一跳读取失败、未通过所有权校验或超过最大跳转次数（循环链接）均返回 `None`。
#[cfg(windows)]
fn resolve_reparse_points_checked(
    path: &Path,
    check_owner: Option<&dyn Fn(windows::Win32::Foundation::HANDLE) -> bool>,
) -> Option<PathBuf> {
    use std::path::Component;

    const MAX_REPARSE_HOPS: usize = 16;

    let mut current_path = path.to_path_buf();
    for _ in 0..MAX_REPARSE_HOPS {
        let mut prefix = PathBuf::new();
        let mut normal_depth = 0usize;
        let mut rewritten = None;
        let mut components = current_path.components();
        while let Some(component) = components.next() {
            match component {
                Component::CurDir => continue,
                Component::ParentDir => {
                    if normal_depth > 0 {
                        prefix.pop();
                        normal_depth -= 1;
                    } else {
                        prefix.push(component.as_os_str());
                    }
                    continue;
                }
                Component::Prefix(_) | Component::RootDir => {
                    prefix.push(component.as_os_str());
                    continue;
                }
                Component::Normal(_) => {
                    prefix.push(component.as_os_str());
                }
            }
            match inspect_reparse_component(&prefix, check_owner) {
                ReparseComponent::Skip => {
                    normal_depth += 1;
                }
                ReparseComponent::Missing => break,
                ReparseComponent::Reject => return None,
                ReparseComponent::Redirect(mut next) => {
                    for rest in components {
                        if !matches!(rest, Component::CurDir) {
                            next.push(rest.as_os_str());
                        }
                    }
                    rewritten = Some(next);
                    break;
                }
            }
        }
        match rewritten {
            None => return Some(current_path),
            Some(next) if next == current_path => return None,
            Some(next) => current_path = next,
        }
    }
    None
}

/// 仅解析父目录上的重解析点，保留末段目录项本身（不解引用末段文件符号链接）。
/// 用于 `remove_file` 与原子替换，确保删除或替换的是链接自身而非其指向的目标文件。
#[cfg(windows)]
fn resolve_entry_reparse_points_checked(
    path: &Path,
    check_owner: Option<&dyn Fn(windows::Win32::Foundation::HANDLE) -> bool>,
) -> Option<PathBuf> {
    let file_name = path.file_name()?;
    let parent = path.parent()?;
    if parent.as_os_str().is_empty() {
        return Some(path.to_path_buf());
    }
    resolve_reparse_points_checked(parent, check_owner)
        .map(|resolved_parent| resolved_parent.join(file_name))
}

/// 正常进程原样返回借用路径（零开销）；当 Windows 进程受 RedirectionGuard 限制时，
/// 解析路径中的目录联接供只读 I/O 使用，调用方仍保留原逻辑路径作为账本定位符。
pub(crate) fn resolve_accessible_path(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    if redirection_trust_enforced() {
        let resolved = resolve_reparse_points(path);
        if resolved != path {
            return Cow::Owned(resolved);
        }
    }
    Cow::Borrowed(path)
}

/// 面向需要写入或执行的目标路径（应用自身账本目录、`CODEX_HOME`、`codex.cmd`）：
/// 仅在受 RedirectionGuard 限制且每一跳重解析点均归当前用户或本机管理员所有时才返回解析路径。
pub(crate) fn resolve_owned_accessible_path(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    if redirection_trust_enforced() {
        if let Some(resolved) =
            resolve_reparse_points_checked(path, Some(&handle_owned_by_current_user_or_admin))
        {
            if resolved != path {
                return Cow::Owned(resolved);
            }
        }
    }
    Cow::Borrowed(path)
}

/// 读取本地数据时，遇到 `ERROR_UNTRUSTED_MOUNT_POINT (448)` 才解析目录联接重试。
pub(crate) fn read_with_junction_fallback<T>(
    path: &Path,
    op: impl Fn(&Path) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let result = op(path);
    #[cfg(windows)]
    if result.as_ref().is_err_and(is_untrusted_mount_point) {
        let resolved = resolve_reparse_points(path);
        if resolved != path {
            return op(&resolved);
        }
    }
    result
}

/// 修改目标文件（需要跟随末段符号链接，如直接覆写或 `canonicalize`）时，遇到 448 仅在每一跳
/// 重解析点均归当前用户或管理员所有时才解析重试；跨用户联接保持拦截并返回原始 448 错误。
pub(crate) fn mutate_with_owned_junction_fallback<T>(
    path: &Path,
    op: impl Fn(&Path) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let result = op(path);
    #[cfg(windows)]
    if result.as_ref().is_err_and(is_untrusted_mount_point) {
        if let Some(resolved) =
            resolve_reparse_points_checked(path, Some(&handle_owned_by_current_user_or_admin))
        {
            if resolved != path {
                return op(&resolved);
            }
        }
    }
    result
}

/// 删除或原子替换目录项（不跟随末段文件符号链接）时，遇到 448 仅解析经过所有权校验的父目录联接。
pub(crate) fn mutate_entry_with_owned_junction_fallback<T>(
    path: &Path,
    op: impl Fn(&Path) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let result = op(path);
    #[cfg(windows)]
    if result.as_ref().is_err_and(is_untrusted_mount_point) {
        if let Some(resolved) =
            resolve_entry_reparse_points_checked(path, Some(&handle_owned_by_current_user_or_admin))
        {
            if resolved != path {
                return op(&resolved);
            }
        }
    }
    result
}

pub(crate) fn path_exists(path: &Path) -> bool {
    read_with_junction_fallback(path, |resolved| resolved.try_exists()).unwrap_or(false)
}

pub(crate) fn is_dir(path: &Path) -> bool {
    metadata(path).is_ok_and(|meta| meta.is_dir())
}

pub(crate) fn is_file(path: &Path) -> bool {
    metadata(path).is_ok_and(|meta| meta.is_file())
}

pub(crate) fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    read_with_junction_fallback(path, |resolved| fs::read(resolved))
}

pub(crate) fn read_to_string(path: &Path) -> std::io::Result<String> {
    read_with_junction_fallback(path, |resolved| fs::read_to_string(resolved))
}

pub(crate) fn read_dir(path: &Path) -> std::io::Result<fs::ReadDir> {
    read_with_junction_fallback(path, |resolved| fs::read_dir(resolved))
}

pub(crate) fn metadata(path: &Path) -> std::io::Result<fs::Metadata> {
    read_with_junction_fallback(path, |resolved| fs::metadata(resolved))
}

pub(crate) fn open_file(path: &Path) -> std::io::Result<fs::File> {
    read_with_junction_fallback(path, |resolved| fs::File::open(resolved))
}

pub(crate) fn create_dir_all(path: &Path) -> std::io::Result<()> {
    let result = fs::create_dir_all(path);
    #[cfg(windows)]
    if let Err(ref error) = result {
        // 当 `path` 自身就是已存在的目录联接（如 `~/.claude`）时，`CreateDirectoryW` 先返回
        // `ERROR_ALREADY_EXISTS (183)`，Rust 标准库内部的 `path.is_dir()` 因 448 为假并原样返回 183。
        let untrusted_existing_junction = error.kind() == std::io::ErrorKind::AlreadyExists
            && fs::metadata(path)
                .err()
                .is_some_and(|meta_error| is_untrusted_mount_point(&meta_error));
        if is_untrusted_mount_point(error) || untrusted_existing_junction {
            if let Some(resolved) =
                resolve_reparse_points_checked(path, Some(&handle_owned_by_current_user_or_admin))
            {
                if resolved != path {
                    return fs::create_dir_all(&resolved);
                }
            }
            if untrusted_existing_junction {
                return Err(std::io::Error::from_raw_os_error(
                    ERROR_UNTRUSTED_MOUNT_POINT,
                ));
            }
        }
    }
    result
}

pub(crate) fn write(path: &Path, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    let bytes = contents.as_ref();
    mutate_with_owned_junction_fallback(path, |resolved| fs::write(resolved, bytes))
}

pub(crate) fn remove_file(path: &Path) -> std::io::Result<()> {
    mutate_entry_with_owned_junction_fallback(path, |resolved| fs::remove_file(resolved))
}

static TEMP_ID: AtomicU64 = AtomicU64::new(0);

pub(crate) fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| anyhow!("Invalid local file path"))?;
    create_dir_all(directory).map_err(|_| anyhow!("Cannot create local file directory"))?;
    let permissions = if private {
        None
    } else {
        metadata(path).ok().map(|metadata| metadata.permissions())
    };
    if permissions
        .as_ref()
        .is_some_and(|permissions| permissions.readonly())
    {
        bail!("The local file is read-only");
    }
    let result = mutate_entry_with_owned_junction_fallback(path, |resolved| {
        let mut temporary = resolved.as_os_str().to_owned();
        temporary.push(format!(
            ".tmp-{}-{}",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let temporary = PathBuf::from(temporary);
        let mut created = false;
        let inner = (|| -> std::io::Result<()> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            created = true;
            if let Some(permissions) = permissions.clone() {
                file.set_permissions(permissions)?;
            }
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, resolved)?;
            Ok(())
        })();
        if inner.is_err() && created {
            let _ = fs::remove_file(&temporary);
        }
        inner
    });
    result.map_err(|_| anyhow!("Cannot atomically write local file"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_windows_verbatim_prefix_handles_drive_unc_and_volume_paths() {
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\E:\data\gemini")),
            PathBuf::from(r"E:\data\gemini")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\??\E:\data\gemini")),
            PathBuf::from(r"E:\data\gemini")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share\gemini")),
            PathBuf::from(r"\\server\share\gemini")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\Volume{1234}\gemini")),
            PathBuf::from(r"\\?\Volume{1234}\gemini")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\??\Volume{1234}\gemini")),
            PathBuf::from(r"\\?\Volume{1234}\gemini")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"E:\data\gemini")),
            PathBuf::from(r"E:\data\gemini")
        );
    }

    #[cfg(windows)]
    const JUNCTION_ENV: &str = "METRIK_TEST_JUNCTION_GEMINI";
    #[cfg(windows)]
    const LEDGER_ENV: &str = "METRIK_TEST_JUNCTION_LEDGER";

    #[cfg(windows)]
    #[test]
    fn redirection_trust_child_reads_agent_usage_through_junction() {
        use std::process::Command;

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target_gemini");
        let cli_dir = target.join("antigravity-cli");
        let conv_dir = target.join("antigravity").join("conversations");
        fs::create_dir_all(&cli_dir).unwrap();
        fs::create_dir_all(&conv_dir).unwrap();
        fs::write(
            target.join("rollout-codex.jsonl"),
            concat!(
                r#"{"type":"session_meta","payload":{"id":"test-codex"}}"#,
                "\n",
                r#"{"timestamp":"2026-09-05T00:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":30,"total_tokens":30}}}}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            target.join("claude.jsonl"),
            r#"{"type":"assistant","timestamp":"2026-09-05T01:00:00Z","sessionId":"test-claude","message":{"id":"message-a","model":"claude-sonnet","usage":{"input_tokens":10,"output_tokens":5}}}"#,
        )
        .unwrap();
        let zcode = rusqlite::Connection::open(target.join("zcode.sqlite")).unwrap();
        zcode
            .execute_batch(
                "CREATE TABLE model_usage (
                    id TEXT, session_id TEXT, model_id TEXT, started_at INTEGER,
                    completed_at INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                    reasoning_tokens INTEGER, cache_read_input_tokens INTEGER,
                    cache_creation_input_tokens INTEGER
                );
                INSERT INTO model_usage VALUES ('usage', 'session', 'test-model', 1000,
                    2000, 21, 9, 0, 0, 0);",
            )
            .unwrap();
        drop(zcode);

        fs::write(
            cli_dir.join("settings.json"),
            r#"{"statusLine":{"type":"","command":"","enabled":true}}"#,
        )
        .unwrap();
        fs::write(
            target.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"tok","scopes":["user:profile"]}}"#,
        )
        .unwrap();
        let grok_logs = target.join("logs");
        fs::create_dir_all(&grok_logs).unwrap();
        fs::write(
            grok_logs.join("unified.jsonl"),
            r#"{"ts":"2026-09-05T02:00:00Z","msg":"billing: fetched credits config","ctx":{"config":{"creditUsagePercent":20.0,"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","end":"2026-09-12T00:00:00Z"}}}}"#,
        )
        .unwrap();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let quota_json = serde_json::json!({
            "receivedAtMs": now_ms,
            "windows": {
                "gemini_5h": { "remainingPercent": 76.5, "resetsAtMs": now_ms + 3_600_000 },
                "gemini_weekly": { "remainingPercent": 83.2, "resetsAtMs": now_ms + 86_400_000 }
            }
        });
        fs::write(
            cli_dir.join("metrik-antigravity-quota.json"),
            serde_json::to_vec(&quota_json).unwrap(),
        )
        .unwrap();

        let db_path = conv_dir.join("session-1.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        drop(conn);

        let junction = root.path().join("link_gemini");
        let mklink = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .output()
            .unwrap();
        assert!(
            mklink.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&mklink.stderr)
        );

        let leaf_target = root.path().join("leaf_target_dir");
        fs::create_dir_all(&leaf_target).unwrap();
        let leaf_junction = target.join("leaf_dir_link");
        assert!(Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &leaf_junction.to_string_lossy(),
                &leaf_target.to_string_lossy(),
            ])
            .output()
            .unwrap()
            .status
            .success());

        let cycle_a = root.path().join("cycle_a");
        let cycle_b = root.path().join("cycle_b");
        let cycle_tmp = root.path().join("cycle_tmp");
        fs::create_dir_all(&cycle_tmp).unwrap();
        assert!(Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &cycle_a.to_string_lossy(),
                &cycle_tmp.to_string_lossy(),
            ])
            .output()
            .unwrap()
            .status
            .success());
        assert!(Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &cycle_b.to_string_lossy(),
                &cycle_a.to_string_lossy(),
            ])
            .output()
            .unwrap()
            .status
            .success());
        let _ = Command::new("cmd")
            .args(["/C", "rmdir", &cycle_a.to_string_lossy()])
            .output();
        assert!(Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &cycle_a.to_string_lossy(),
                &cycle_b.to_string_lossy(),
            ])
            .output()
            .unwrap()
            .status
            .success());

        let ledger = root.path().join("ledger.db");
        let exe = std::env::current_exe().unwrap();
        let output = Command::new(exe)
            .args([
                "--exact",
                "local_file::tests::redirection_trust_child_worker",
                "--nocapture",
            ])
            .env(JUNCTION_ENV, &junction)
            .env(LEDGER_ENV, &ledger)
            .output()
            .unwrap();

        let _ = Command::new("cmd")
            .args(["/C", "rmdir", &leaf_junction.to_string_lossy()])
            .output();
        let _ = Command::new("cmd")
            .args(["/C", "rmdir", &cycle_a.to_string_lossy()])
            .output();
        let _ = Command::new("cmd")
            .args(["/C", "rmdir", &cycle_b.to_string_lossy()])
            .output();
        let _ = Command::new("cmd")
            .args(["/C", "rmdir", &junction.to_string_lossy()])
            .output();

        assert!(
            output.status.success(),
            "child worker failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        print!("{}", String::from_utf8_lossy(&output.stdout));
    }

    #[cfg(windows)]
    #[test]
    fn redirection_trust_child_worker() {
        use crate::adapters::{
            AgentAdapter, AntigravityAdapter, ClaudeAdapter, CodexAdapter, ZcodeAdapter,
        };
        use crate::antigravity_hook::AntigravityHook;
        use crate::domain::AntigravityQuotaRefreshStatus;
        use crate::quota::refresh_antigravity_quota_from;
        use windows::Win32::System::Threading::{
            ProcessRedirectionTrustPolicy, SetProcessMitigationPolicy,
        };

        let Ok(junction_raw) = std::env::var(JUNCTION_ENV) else {
            return;
        };
        let ledger = PathBuf::from(std::env::var(LEDGER_ENV).unwrap());
        let junction = PathBuf::from(junction_raw);

        let flags: u32 = 1;
        let enforced = unsafe {
            SetProcessMitigationPolicy(
                ProcessRedirectionTrustPolicy,
                (&flags as *const u32).cast::<std::ffi::c_void>(),
                std::mem::size_of::<u32>(),
            )
            .is_ok()
        };

        if enforced {
            assert!(
                redirection_trust_enforced(),
                "RedirectionGuard must be reported as enforced"
            );
        }
        assert!(
            reparse_point_owned_by_current_user_or_admin(&junction),
            "junction created by the current test user must pass SID ownership check"
        );
        assert!(
            resolve_reparse_points_checked(
                &junction.join("antigravity-cli").join("settings.json"),
                Some(&|_| false),
            )
            .is_none(),
            "untrusted-owner junctions must be rejected for mutations"
        );
        // Elevated Windows runners create trusted junctions, even when this policy is on.
        let raw_settings =
            fs::read_to_string(junction.join("antigravity-cli").join("settings.json"));
        if let Err(raw_err) = raw_settings {
            assert!(enforced);
            assert_eq!(
                raw_err.raw_os_error(),
                Some(ERROR_UNTRUSTED_MOUNT_POINT),
                "expected ERROR_UNTRUSTED_MOUNT_POINT (448), got {raw_err:?}"
            );
            println!("Raw filesystem read rejected with Windows error 448");
        } else {
            println!("Windows accepted the junction created by this runner");
        }

        let codex = CodexAdapter::with_roots(vec![junction.clone()]);
        let claude = ClaudeAdapter::with_roots(vec![junction.clone()]);
        let zcode = ZcodeAdapter::with_database(junction.join("zcode.sqlite"));
        for (adapter, filename, event_count) in [
            (&codex as &dyn AgentAdapter, "rollout-codex.jsonl", 1),
            (&claude as &dyn AgentAdapter, "claude.jsonl", 1),
            (&zcode as &dyn AgentAdapter, "zcode.sqlite", 1),
        ] {
            let candidate = adapter
                .discover(0)
                .into_iter()
                .find(|candidate| candidate.path.ends_with(filename))
                .unwrap();
            let parsed = adapter.parse(&candidate, 0).unwrap();
            assert_eq!(parsed.source.locator, junction.join(filename));
            assert_eq!(parsed.source.events.len(), event_count);
        }

        let hook = AntigravityHook::with_dir(junction.join("antigravity-cli"));
        let status = hook
            .status()
            .expect("hook status should succeed via junction resolution");
        assert!(
            status.snapshot_error.is_none(),
            "unexpected snapshot error: {:?}",
            status.snapshot_error
        );
        assert!(status.last_data_at_ms.is_some());

        let refresh = refresh_antigravity_quota_from(&ledger, true, &hook);
        assert_eq!(refresh.status, AntigravityQuotaRefreshStatus::Imported);
        assert_eq!(refresh.window_count, 2);

        let adapter = AntigravityAdapter::from_gemini_dir(&junction);
        let candidates = adapter.discover(0);
        assert!(
            adapter.discovery_errors().is_empty(),
            "unexpected discovery errors: {:?}",
            adapter.discovery_errors()
        );
        assert_eq!(candidates.len(), 1);
        assert!(
            candidates[0].path.starts_with(&junction),
            "logical locator must stay under the junction path: {:?}",
            candidates[0].path
        );
        let parsed = adapter
            .parse(&candidates[0], 0)
            .expect("SQLite parse should succeed through junction");
        assert_eq!(parsed.source.locator, candidates[0].path);

        assert!(path_exists(&candidates[0].path));
        assert!(!path_exists(
            &junction
                .join("antigravity")
                .join("conversations")
                .join("missing.db")
        ));
        let oauth = crate::claude_oauth::ClaudeOauth::with_dir(junction.clone());
        let oauth_status = oauth.status(true);
        assert!(oauth_status.credentials_present && oauth_status.scope_ok);
        let grok_samples = crate::adapters::fetch_grok_quota_snapshot(&junction)
            .expect("Grok quota snapshot should read through junction");
        assert_eq!(grok_samples.len(), 1);

        // Same-user junction mutations (install, stale-path repair, uninstall) must succeed cleanly.
        let installed = hook
            .install()
            .expect("hook install should succeed on a current-user-owned junction");
        assert!(installed.installed);
        assert!(!hook.repair().expect("healthy hook should not rewrite"));
        crate::local_file::write(
            &junction.join("antigravity-cli").join("settings.json"),
            r#"{"statusLine":{"type":"command","command":"C:\\PROGRA~1\\Metrik\\metrik.exe --antigravity-hook","enabled":true}}"#,
        )
        .unwrap();
        assert!(
            hook.repair()
                .expect("stale MSI hook path should repair through owned junction"),
            "moved metrik.exe command must self-heal on startup"
        );
        let uninstalled = hook
            .uninstall()
            .expect("hook uninstall should clean up on a current-user-owned junction");
        assert!(!uninstalled.installed);
        assert!(!uninstalled.replaced);
        assert!(hook.quota_snapshot().unwrap().is_none());

        // Root directory itself being a junction (e.g. `~/.claude -> E:\...`):
        // `create_dir_all` hits `AlreadyExists (183)` + `448` and must still succeed for owned junctions.
        create_dir_all(&junction)
            .expect("create_dir_all directly on an owned junction root must succeed");
        let claude_hook = crate::claude_hook::ClaudeHook::with_dir(junction.clone());
        let claude_installed = claude_hook
            .install()
            .expect("ClaudeHook install directly on a junction root must succeed");
        assert!(claude_installed.installed);
        let claude_uninstalled = claude_hook
            .uninstall()
            .expect("ClaudeHook uninstall directly on a junction root must succeed");
        assert!(!claude_uninstalled.installed);

        // Reparse loops must return None rather than a partially resolved path.
        let root_dir = junction.parent().unwrap();
        assert!(
            resolve_reparse_points_checked(&root_dir.join("cycle_a").join("file.json"), None)
                .is_none(),
            "reparse cycle must be rejected instead of returning a partial path"
        );

        // Entry-level resolution (used by remove_file / write_atomic) must resolve ancestor
        // junctions without dereferencing a leaf reparse point.
        let resolved_parent = resolve_reparse_points(&junction);
        let entry_resolved =
            resolve_entry_reparse_points_checked(&junction.join("leaf_dir_link"), None)
                .expect("entry resolution should resolve ancestor junction");
        assert_eq!(
            entry_resolved,
            resolved_parent.join("leaf_dir_link"),
            "leaf reparse entry must not be dereferenced to leaf_target_dir"
        );

        // When file symlink creation is permitted (Developer Mode or elevated CI), verify
        // remove_file and write_atomic operate on the symlink entry itself, never its target.
        let real_file = root_dir.join("real_target.txt");
        fs::write(&real_file, b"keep-target").unwrap();
        let symlink_in_junction = resolved_parent.join("leaf_file_symlink.txt");
        if std::os::windows::fs::symlink_file(&real_file, &symlink_in_junction).is_ok() {
            let logical_symlink = junction.join("leaf_file_symlink.txt");
            remove_file(&logical_symlink)
                .expect("remove_file should delete symlink through junction");
            assert_eq!(
                fs::read(&real_file).unwrap(),
                b"keep-target",
                "remove_file fallback must delete the symlink, not its target file"
            );
            std::os::windows::fs::symlink_file(&real_file, &symlink_in_junction).unwrap();
            write_atomic(&logical_symlink, b"replaced-entry", false)
                .expect("write_atomic should replace directory entry through junction");
            assert_eq!(
                fs::read(&real_file).unwrap(),
                b"keep-target",
                "write_atomic fallback must not overwrite symlink target"
            );
            assert_eq!(read(&logical_symlink).unwrap(), b"replaced-entry");
            remove_file(&logical_symlink).unwrap();
        }

        // Metrik's own app-local-data ledger living behind an owned junction must resolve cleanly
        // without falling back to a temporary emergency session ledger.
        let junction_app_dir = junction.join("metrik_app_local_data");
        let logical_ledger = junction_app_dir.join("usage.sqlite3");
        let resolved_ledger = crate::resolve_database_path(&logical_ledger, &logical_ledger)
            .expect("resolve_database_path should succeed through owned junction");
        let opened = crate::storage::open_database(&resolved_ledger)
            .expect("open_database should succeed on junction-backed app data");
        drop(opened);
        let ro = crate::storage::open_database_read_only(&logical_ledger)
            .expect("open_database_read_only should succeed through junction");
        drop(ro);
        assert!(matches!(
            crate::surface_prefs::read_stored(&logical_ledger),
            crate::surface_prefs::StoredFloatingSurfaces::Missing
        ));
    }
}
