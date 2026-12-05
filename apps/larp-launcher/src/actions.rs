//! Privileged/desktop actions, safe cache clearing, D3D12 Agility SDK download & verification,
//! and process launching for `larp-launcher`.
//!
//! Copyright (C) 2026 Larp contributors (GPL-3.0-or-later).
//! NuGet Microsoft.Direct3D.D3D12 fetch + Authenticode verification workflow
//! inspired by Foxhound (`readmet3xt-lab/foxhound`, GPL-3.0-or-later).

use std::collections::HashMap;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

use anyhow::{Context, Result, bail};

use crate::config::{BudgetSelection, ConsoleSelection};
use crate::detect::{GpuInfo, recommend_profile};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const AGILITY_VERSION: &str = "1.620.2";
const AGILITY_HOST: &str = "api.nuget.org";
const AGILITY_PATH: &str = "/v3-flatcontainer/microsoft.direct3d.d3d12/1.620.2/microsoft.direct3d.d3d12.1.620.2.nupkg";
const CACHE_SUBDIRS: [&str; 3] = ["shaders", "images", "dstorage"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElevationOutcome {
    Success,
    Cancelled,
}

/// Opens the native Windows folder picker (`IFileOpenDialog`).
pub fn pick_folder(initial: Option<&Path>) -> Option<PathBuf> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize,
    };
    use windows::Win32::UI::Shell::{
        FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem,
        SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
    };
    use windows::core::PCWSTR;

    unsafe {
        let co_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let initialized = co_hr.is_ok();

        let result = (|| -> Option<PathBuf> {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let opts = dialog.GetOptions().ok()?;
            dialog
                .SetOptions(opts | FOS_PICKFOLDERS | FOS_PATHMUSTEXIST | FOS_FORCEFILESYSTEM)
                .ok()?;

            if let Some(dir) = initial.filter(|d| d.is_dir()) {
                let wide = to_wide(dir.as_os_str());
                if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide.as_ptr()), None) {
                    let _ = dialog.SetFolder(&item);
                }
            }

            if dialog.Show(None).is_err() {
                return None;
            }
            let item = dialog.GetResult().ok()?;
            let raw_path = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = PathBuf::from(raw_path.to_string().ok()?);
            CoTaskMemFree(Some(raw_path.0.cast()));
            Some(path)
        })();

        if initialized {
            CoUninitialize();
        }
        result
    }
}

pub fn open_folder(path: &Path) -> Result<()> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, w};

    if !path.exists() {
        fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
    }
    let wide = to_wide(path.as_os_str());
    let res = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res.0 as isize) <= 32 {
        bail!("failed to open folder {}", path.display());
    }
    Ok(())
}

/// Counts total byte size of the known derived cache subfolders (`shaders`, `images`, `dstorage`).
pub fn measure_cache_bytes(cache_dir: &Path) -> u64 {
    let mut total = 0u64;
    for sub in CACHE_SUBDIRS {
        let dir = cache_dir.join(sub);
        if dir.is_dir() {
            total = total.saturating_add(dir_size_recursive(&dir));
        }
    }
    total
}

fn dir_size_recursive(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            total = total.saturating_add(dir_size_recursive(&path));
        } else if let Ok(meta) = entry.metadata() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Safely removes only `shaders`, `images`, and `dstorage` under `cache_dir`.
/// Refuses drive roots and refuses touching `data_dir` or `game_dir`.
pub fn clear_cache(cache_dir: &Path, data_dir: &Path, game_dir: Option<&Path>) -> Result<u64> {
    if cache_dir.as_os_str().is_empty() || cache_dir.parent().is_none() {
        bail!("refusing to clear an empty or root directory");
    }
    let norm = |p: &Path| {
        p.canonicalize()
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .to_ascii_lowercase()
    };
    let cache_norm = norm(cache_dir);
    let data_norm = norm(data_dir);
    if cache_norm == data_norm {
        bail!("cache folder cannot be the same as save/data folder");
    }
    if let Some(game) = game_dir
        && cache_norm == norm(game)
    {
        bail!("cache folder cannot be the same as title folder");
    }

    let mut freed = 0u64;
    for sub in CACHE_SUBDIRS {
        let target = cache_dir.join(sub);
        if target.is_dir() {
            let t_norm = norm(&target);
            if t_norm == data_norm {
                bail!("refusing to remove save/data folder");
            }
            freed = freed.saturating_add(dir_size_recursive(&target));
            fs::remove_dir_all(&target)
                .with_context(|| format!("removing {}", target.display()))?;
        }
    }
    Ok(freed)
}

pub fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * MIB;
    if (bytes as f64) >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB)
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Runs `larp.exe nv-profile --mb <mb>` with UAC elevation (`runas`).
pub fn run_nv_profile_elevated(larp_exe: &Path, mb: u32) -> Result<ElevationOutcome> {
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::{PCWSTR, w};

    let exe_w = to_wide(larp_exe.as_os_str());
    let params = format!("nv-profile --mb {mb}");
    let params_w: Vec<u16> = params.encode_utf16().chain(std::iter::once(0)).collect();
    let dir_w = larp_exe.parent().map(|d| to_wide(d.as_os_str()));

    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        hwnd: Default::default(),
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe_w.as_ptr()),
        lpParameters: PCWSTR(params_w.as_ptr()),
        lpDirectory: dir_w
            .as_ref()
            .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
        nShow: SW_HIDE.0,
        hInstApp: Default::default(),
        lpIDList: std::ptr::null_mut(),
        lpClass: PCWSTR::null(),
        hkeyClass: Default::default(),
        dwHotKey: 0,
        Anonymous: unsafe { std::mem::zeroed() },
        hProcess: Default::default(),
    };

    let ok = unsafe { ShellExecuteExW(&mut info) };
    if let Err(err) = ok {
        let code = unsafe { GetLastError() };
        if code == ERROR_CANCELLED || err.code() == ERROR_CANCELLED.to_hresult() {
            return Ok(ElevationOutcome::Cancelled);
        }
        return Err(err).context("ShellExecuteExW runas failed");
    }

    if !info.hProcess.is_invalid() {
        let wait = unsafe { WaitForSingleObject(info.hProcess, INFINITE) };
        let mut exit_code = 1u32;
        if wait == WAIT_OBJECT_0 {
            let _ = unsafe { GetExitCodeProcess(info.hProcess, &mut exit_code) };
        }
        let _ = unsafe { CloseHandle(info.hProcess) };
        if exit_code != 0 {
            bail!("elevated `larp nv-profile --mb {mb}` exited with code {exit_code}");
        }
    }
    Ok(ElevationOutcome::Success)
}

/// Downloads Microsoft.Direct3D.D3D12 1.620.2 from NuGet, verifies Microsoft Authenticode
/// signatures on `D3D12Core.dll` and `d3d12SDKLayers.dll`, and installs them into `<root>\D3D12\`.
pub fn install_agility_sdk(runtime_root: &Path) -> Result<()> {
    let nupkg = download_agility_nupkg()?;
    let entries = extract_zip_entries(
        &nupkg,
        &[
            "build/native/bin/x64/d3d12core.dll",
            "build/native/bin/x64/d3d12sdklayers.dll",
        ],
    )?;

    let core_bytes = entries
        .get("build/native/bin/x64/d3d12core.dll")
        .context("D3D12Core.dll missing inside NuGet package")?;
    let layers_bytes = entries
        .get("build/native/bin/x64/d3d12sdklayers.dll")
        .context("d3d12SDKLayers.dll missing inside NuGet package")?;

    let staging = runtime_root.join(format!(
        "D3D12.staging.{}",
        std::process::id()
    ));
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    fs::create_dir_all(&staging).with_context(|| format!("creating {}", staging.display()))?;

    let verify_result = (|| -> Result<()> {
        let core_stage = staging.join("D3D12Core.dll");
        let layers_stage = staging.join("d3d12SDKLayers.dll");
        fs::write(&core_stage, core_bytes)?;
        fs::write(&layers_stage, layers_bytes)?;

        verify_microsoft_signature(&core_stage)?;
        verify_microsoft_signature(&layers_stage)?;

        let final_dir = runtime_root.join("D3D12");
        fs::create_dir_all(&final_dir)
            .with_context(|| format!("creating {}", final_dir.display()))?;
        copy_atomic(&core_stage, &final_dir.join("D3D12Core.dll"))?;
        copy_atomic(&layers_stage, &final_dir.join("d3d12SDKLayers.dll"))?;
        Ok(())
    })();

    let _ = fs::remove_dir_all(&staging);
    verify_result
}

fn copy_atomic(src: &Path, dst: &Path) -> Result<()> {
    let part = dst.with_extension("dll.part");
    fs::copy(src, &part).with_context(|| format!("copying {}", dst.display()))?;
    fs::rename(&part, dst).with_context(|| format!("renaming {}", dst.display()))?;
    Ok(())
}

fn download_agility_nupkg() -> Result<Vec<u8>> {
    use windows::Win32::Networking::WinHttp::{
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY,
    };

    // Try OS automatic proxy first, then direct fallback if the local proxy refuses nuget.org.
    let first = download_winhttp(AGILITY_HOST, AGILITY_PATH, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY);
    match first {
        Ok(bytes) => Ok(bytes),
        Err(first_err) => download_winhttp(AGILITY_HOST, AGILITY_PATH, WINHTTP_ACCESS_TYPE_NO_PROXY)
            .with_context(|| format!("automatic proxy failed ({first_err:#}); direct fallback failed")),
    }
}

fn download_winhttp(
    host: &str,
    path: &str,
    access: windows::Win32::Networking::WinHttp::WINHTTP_ACCESS_TYPE,
) -> Result<Vec<u8>> {
    use windows::Win32::Networking::WinHttp::{
        WINHTTP_FLAG_SECURE, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
        WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders,
        WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    };
    use windows::core::{PCWSTR, w};

    struct HandleGuard(*mut core::ffi::c_void);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    let agent: Vec<u16> = format!("larp-launcher/{AGILITY_VERSION}\0")
        .encode_utf16()
        .collect();
    let host_w: Vec<u16> = host.encode_utf16().chain(std::iter::once(0)).collect();
    let path_w: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();

    unsafe {
        let session = HandleGuard(WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            access,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ));
        if session.0.is_null() {
            bail!("WinHttpOpen failed");
        }

        let conn = HandleGuard(WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), 443, 0));
        if conn.0.is_null() {
            bail!("WinHttpConnect({host}) failed");
        }

        let req = HandleGuard(WinHttpOpenRequest(
            conn.0,
            w!("GET"),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ));
        if req.0.is_null() {
            bail!("WinHttpOpenRequest failed");
        }

        WinHttpSendRequest(req.0, None, None, 0, 0, 0).context("WinHttpSendRequest failed")?;
        WinHttpReceiveResponse(req.0, std::ptr::null_mut()).context("WinHttpReceiveResponse failed")?;

        let mut status_buf = [0u16; 16];
        let mut status_len = (status_buf.len() * size_of::<u16>()) as u32;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE,
            PCWSTR::null(),
            Some(status_buf.as_mut_ptr().cast()),
            &mut status_len,
            std::ptr::null_mut(),
        )
        .context("WinHttpQueryHeaders failed")?;
        let status_chars = (status_len as usize) / size_of::<u16>();
        let status_str = String::from_utf16_lossy(&status_buf[..status_chars]);
        let status_code: u32 = status_str.trim().parse().unwrap_or(0);
        if status_code != 200 {
            bail!("HTTP {status_code} downloading Agility SDK from {host}");
        }

        let mut body = Vec::with_capacity(22 * 1024 * 1024);
        loop {
            let mut avail = 0u32;
            WinHttpQueryDataAvailable(req.0, &mut avail)
                .context("WinHttpQueryDataAvailable failed")?;
            if avail == 0 {
                break;
            }
            let start = body.len();
            body.resize(start + avail as usize, 0);
            let mut read = 0u32;
            WinHttpReadData(req.0, body[start..].as_mut_ptr().cast(), avail, &mut read)
                .context("WinHttpReadData failed")?;
            body.truncate(start + read as usize);
            if read == 0 {
                break;
            }
        }
        Ok(body)
    }
}

fn verify_microsoft_signature(file_path: &Path) -> Result<()> {
    use windows::Win32::Security::Cryptography::{
        CERT_NAME_SIMPLE_DISPLAY_TYPE, CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED,
        CERT_QUERY_FORMAT_FLAG_BINARY, CERT_QUERY_OBJECT_FILE, CertCloseStore,
        CertEnumCertificatesInStore, CertGetNameStringW, CryptMsgClose, CryptQueryObject,
        HCERTSTORE,
    };
    use windows::Win32::Security::WinTrust::{
        WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
        WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY,
        WTD_UI_NONE, WinVerifyTrust,
    };
    use windows::core::PCWSTR;

    let wide = to_wide(file_path.as_os_str());
    unsafe {
        let mut file_info = WINTRUST_FILE_INFO {
            cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
            pcwszFilePath: PCWSTR(wide.as_ptr()),
            hFile: Default::default(),
            pgKnownSubject: std::ptr::null_mut(),
        };
        let mut data = WINTRUST_DATA {
            cbStruct: size_of::<WINTRUST_DATA>() as u32,
            pPolicyCallbackData: std::ptr::null_mut(),
            pSIPClientData: std::ptr::null_mut(),
            dwUIChoice: WTD_UI_NONE,
            fdwRevocationChecks: WTD_REVOKE_NONE,
            dwUnionChoice: WTD_CHOICE_FILE,
            Anonymous: WINTRUST_DATA_0 {
                pFile: &mut file_info,
            },
            dwStateAction: WTD_STATEACTION_VERIFY,
            hWVTStateData: Default::default(),
            pwszURLReference: Default::default(),
            dwProvFlags: Default::default(),
            dwUIContext: Default::default(),
            pSignatureSettings: std::ptr::null_mut(),
        };
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let trust_status = WinVerifyTrust(Default::default(), &mut action, (&raw mut data).cast());
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        let _ = WinVerifyTrust(Default::default(), &mut action, (&raw mut data).cast());
        if trust_status != 0 {
            bail!(
                "Authenticode verification failed for {} (status {trust_status:#x})",
                file_path.display()
            );
        }

        let mut store = HCERTSTORE::default();
        let mut msg: *mut core::ffi::c_void = std::ptr::null_mut();
        CryptQueryObject(
            CERT_QUERY_OBJECT_FILE,
            wide.as_ptr().cast(),
            CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED,
            CERT_QUERY_FORMAT_FLAG_BINARY,
            0,
            None,
            None,
            None,
            Some(&mut store),
            Some(&mut msg),
            None,
        )
        .with_context(|| format!("reading embedded certificate of {}", file_path.display()))?;

        let mut has_microsoft = false;
        let mut cert = CertEnumCertificatesInStore(store, None);
        while !cert.is_null() {
            let mut name_buf = [0u16; 256];
            let written = CertGetNameStringW(
                cert,
                CERT_NAME_SIMPLE_DISPLAY_TYPE,
                0,
                None,
                Some(&mut name_buf),
            );
            if written > 1 {
                let name = String::from_utf16_lossy(&name_buf[..(written as usize - 1)]);
                if name.contains("Microsoft") {
                    has_microsoft = true;
                }
            }
            cert = CertEnumCertificatesInStore(store, Some(cert));
        }

        let _ = CertCloseStore(Some(store), 0);
        if !msg.is_null() {
            let _ = CryptMsgClose(Some(msg));
        }

        if !has_microsoft {
            bail!("{} is not signed by Microsoft", file_path.display());
        }
    }
    Ok(())
}

/// Minimal pure-Rust ZIP extractor supporting Store (method 0) and Deflate (method 8 via `zlib-rs`)
/// for `.nupkg` archives. Paths in `wanted` are matched case-insensitively with `/` separators.
pub fn extract_zip_entries(zip_bytes: &[u8], wanted: &[&str]) -> Result<HashMap<String, Vec<u8>>> {
    let eocd_pos = find_eocd(zip_bytes).context("invalid ZIP archive (EOCD not found)")?;
    let total_entries = read_u16_le(zip_bytes, eocd_pos + 10)? as usize;
    let cd_offset = read_u32_le(zip_bytes, eocd_pos + 16)? as usize;

    let mut result = HashMap::new();
    let mut cursor = cd_offset;
    for _ in 0..total_entries {
        if read_u32_le(zip_bytes, cursor)? != 0x0201_4B50 {
            bail!("corrupt ZIP central directory entry");
        }
        let method = read_u16_le(zip_bytes, cursor + 10)?;
        let expected_crc = read_u32_le(zip_bytes, cursor + 16)?;
        let comp_size = read_u32_le(zip_bytes, cursor + 20)? as usize;
        let uncomp_size = read_u32_le(zip_bytes, cursor + 24)? as usize;
        let name_len = read_u16_le(zip_bytes, cursor + 28)? as usize;
        let extra_len = read_u16_le(zip_bytes, cursor + 30)? as usize;
        let comment_len = read_u16_le(zip_bytes, cursor + 32)? as usize;
        let local_offset = read_u32_le(zip_bytes, cursor + 42)? as usize;

        let name_start = cursor + 46;
        let name_bytes = zip_bytes
            .get(name_start..name_start + name_len)
            .context("truncated ZIP entry name")?;
        let norm_name = String::from_utf8_lossy(name_bytes)
            .replace('\\', "/")
            .to_ascii_lowercase();

        cursor = name_start + name_len + extra_len + comment_len;

        if !wanted.iter().any(|w| w.eq_ignore_ascii_case(&norm_name)) {
            continue;
        }

        if read_u32_le(zip_bytes, local_offset)? != 0x0403_4B50 {
            bail!("corrupt ZIP local file header for {norm_name}");
        }
        let l_name_len = read_u16_le(zip_bytes, local_offset + 26)? as usize;
        let l_extra_len = read_u16_le(zip_bytes, local_offset + 28)? as usize;
        let data_start = local_offset + 30 + l_name_len + l_extra_len;
        let comp_slice = zip_bytes
            .get(data_start..data_start + comp_size)
            .context("truncated ZIP entry data")?;

        let data = match method {
            0 => comp_slice.to_vec(),
            8 => inflate_raw(comp_slice, uncomp_size)
                .with_context(|| format!("decompressing {norm_name}"))?,
            other => bail!("unsupported ZIP compression method {other} for {norm_name}"),
        };
        if data.len() != uncomp_size {
            bail!("size mismatch extracting {norm_name}");
        }
        if crc32(&data) != expected_crc {
            bail!("CRC32 mismatch extracting {norm_name}");
        }
        result.insert(norm_name, data);
    }

    Ok(result)
}

fn find_eocd(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 22 {
        return None;
    }
    let min_pos = bytes.len().saturating_sub(22 + 65535);
    (min_pos..=bytes.len() - 22)
        .rev()
        .find(|&i| bytes[i..i + 4] == 0x0605_4B50u32.to_le_bytes())
}

fn read_u16_le(bytes: &[u8], at: usize) -> Result<u16> {
    let slice = bytes.get(at..at + 2).context("unexpected EOF reading u16")?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], at: usize) -> Result<u32> {
    let slice = bytes.get(at..at + 4).context("unexpected EOF reading u32")?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn inflate_raw(packed: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut state = zlib_rs::Inflate::new(false, 15);
    let mut out = vec![0u8; expected_len];
    let (mut in_pos, mut out_pos) = (0usize, 0usize);
    loop {
        let status = state
            .decompress(
                &packed[in_pos..],
                &mut out[out_pos..],
                zlib_rs::InflateFlush::NoFlush,
            )
            .map_err(|e| anyhow::anyhow!("zlib inflate error: {e:?}"))?;
        let next_in = state.total_in() as usize;
        let next_out = state.total_out() as usize;
        match status {
            zlib_rs::Status::StreamEnd => {
                out.truncate(next_out);
                return Ok(out);
            }
            zlib_rs::Status::Ok if next_in != in_pos || next_out != out_pos => {
                in_pos = next_in;
                out_pos = next_out;
            }
            other => bail!("unexpected inflate status {other:?}"),
        }
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

pub fn effective_console(selected: ConsoleSelection, gpu: Option<&GpuInfo>) -> ConsoleSelection {
    match selected {
        ConsoleSelection::Auto => recommend_profile(gpu).console,
        other => other,
    }
}

pub fn effective_stream_budget(selected: BudgetSelection, gpu: Option<&GpuInfo>) -> Option<u64> {
    match selected {
        BudgetSelection::Auto => match recommend_profile(gpu).stream_budget {
            BudgetSelection::Mb(mb) => Some(mb),
            BudgetSelection::Auto | BudgetSelection::Default => None,
        },
        BudgetSelection::Default => None,
        BudgetSelection::Mb(mb) => Some(mb),
    }
}

pub struct LaunchParams<'a> {
    pub larp_exe: &'a Path,
    pub game_dir: &'a Path,
    pub game_exe: &'a Path,
    pub data_dir: &'a Path,
    pub cache_dir: &'a Path,
    pub dlss_dir: Option<&'a Path>,
    pub fsr_dir: Option<&'a Path>,
    pub shader_replace_dir: &'a Path,
    pub console: ConsoleSelection,
    pub stream_budget_mb: Option<u64>,
    pub language: &'a str,
}

pub fn spawn_larp(params: &LaunchParams<'_>) -> Result<Child> {
    let runtime_dir = params
        .larp_exe
        .parent()
        .unwrap_or_else(|| Path::new("."));

    fs::create_dir_all(params.data_dir)
        .with_context(|| format!("creating {}", params.data_dir.display()))?;
    fs::create_dir_all(params.cache_dir)
        .with_context(|| format!("creating {}", params.cache_dir.display()))?;

    let mut cmd = Command::new(params.larp_exe);
    cmd.current_dir(runtime_dir)
        .arg("run")
        .arg(params.game_exe)
        .arg("--execute")
        .arg("--console")
        .arg(match params.console {
            ConsoleSelection::SeriesS => "series-s",
            ConsoleSelection::Auto | ConsoleSelection::SeriesX => "series-x",
        });

    if let Some(mb) = params.stream_budget_mb {
        cmd.arg("--stream-budget").arg(mb.to_string());
    }

    cmd.env("LARP_GAME_DIR", params.game_dir)
        .env("LARP_DATA_DIR", params.data_dir)
        .env("LARP_CACHE_DIR", params.cache_dir)
        .env("LARP_SHADER_REPLACE", params.shader_replace_dir);

    if !params.language.is_empty() && !params.language.eq_ignore_ascii_case("auto") {
        cmd.env("LARP_LANGUAGE", params.language);
    }
    if let Some(dlss) = params.dlss_dir {
        cmd.env("LARP_DLSS_PATH", dlss);
    }
    if let Some(fsr) = params.fsr_dir {
        cmd.env("LARP_FSR_PATH", fsr);
    }

    cmd.spawn()
        .with_context(|| format!("launching {}", params.larp_exe.display()))
}

pub fn run_zip_logs(larp_exe: &Path, data_dir: &Path) -> Result<String> {
    let runtime_dir = larp_exe.parent().unwrap_or_else(|| Path::new("."));
    let out = Command::new(larp_exe)
        .current_dir(runtime_dir)
        .arg("zip-logs")
        .env("LARP_DATA_DIR", data_dir)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("running larp.exe zip-logs")?;

    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        bail!("{}", combined.trim());
    }

    for line in combined.lines() {
        let t = line.trim();
        if let Some(at) = t.to_ascii_lowercase().find("larp-logs-") {
            return Ok(t[at..].trim().to_owned());
        }
        if t.to_ascii_lowercase().ends_with(".zip") {
            return Ok(t.to_owned());
        }
    }

    let logs_dir = runtime_dir.join("logs");
    if let Ok(entries) = fs::read_dir(&logs_dir) {
        let mut zips: Vec<_> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")))
            .collect();
        zips.sort();
        if let Some(newest) = zips.pop() {
            return Ok(newest.display().to_string());
        }
    }
    Ok(logs_dir.display().to_string())
}

pub fn logs_folder_for(larp_exe: Option<&Path>, fallback_dir: &Path) -> PathBuf {
    let base = larp_exe
        .and_then(Path::parent)
        .unwrap_or(fallback_dir);
    base.join("logs")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitDiagnosis {
    Clean,
    DeviceRemoved,
    AccessViolation,
    WaterTarget,
    Breakpoint,
    Other,
}

pub fn classify_exit_code(code: i32) -> ExitDiagnosis {
    match code {
        0 => ExitDiagnosis::Clean,
        -2005270523 | -2005270522 => ExitDiagnosis::DeviceRemoved, // 0x887A0005 / 0x887A0006
        -1073741819 => ExitDiagnosis::AccessViolation,            // 0xC0000005
        -1073740791 => ExitDiagnosis::WaterTarget,                // 0xC0000409
        -2147483645 => ExitDiagnosis::Breakpoint,                 // 0x80000003
        _ => ExitDiagnosis::Other,
    }
}

pub fn format_exit_hex(code: i32) -> String {
    format!("0x{:08X}", code as u32)
}

fn to_wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Builds a tiny in-memory Store ZIP archive (used by unit tests).
#[cfg(test)]
fn make_store_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut offset = 0u32;
    for &(name, data) in entries {
        let nb = name.as_bytes();
        let c = crc32(data);
        let sz = data.len() as u32;

        let mut local = Vec::new();
        local.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        local.extend_from_slice(&20u16.to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes());
        local.extend_from_slice(&0u32.to_le_bytes());
        local.extend_from_slice(&c.to_le_bytes());
        local.extend_from_slice(&sz.to_le_bytes());
        local.extend_from_slice(&sz.to_le_bytes());
        local.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes());
        local.extend_from_slice(nb);

        out.write_all(&local).unwrap();
        out.write_all(data).unwrap();

        central.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&c.to_le_bytes());
        central.extend_from_slice(&sz.to_le_bytes());
        central.extend_from_slice(&sz.to_le_bytes());
        central.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(nb);

        offset += (local.len() + data.len()) as u32;
    }

    let cd_offset = offset;
    let cd_size = central.len() as u32;
    out.write_all(&central).unwrap();
    out.write_all(&0x0605_4B50u32.to_le_bytes()).unwrap();
    out.write_all(&0u32.to_le_bytes()).unwrap();
    out.write_all(&(entries.len() as u16).to_le_bytes()).unwrap();
    out.write_all(&(entries.len() as u16).to_le_bytes()).unwrap();
    out.write_all(&cd_size.to_le_bytes()).unwrap();
    out.write_all(&cd_offset.to_le_bytes()).unwrap();
    out.write_all(&0u16.to_le_bytes()).unwrap();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("larp_actions_test_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn clear_cache_only_removes_whitelisted_subdirs_and_protects_data() {
        let root = temp_dir("cache_safety");
        let cache = root.join("cache");
        let data = root.join("data");
        fs::create_dir_all(cache.join("shaders")).unwrap();
        fs::create_dir_all(cache.join("custom_keep")).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(cache.join("shaders").join("a.bin"), vec![1u8; 64]).unwrap();
        fs::write(cache.join("custom_keep").join("keep.txt"), b"ok").unwrap();
        fs::write(data.join("save.dat"), b"save").unwrap();

        assert!(clear_cache(&data, &data, None).is_err());
        assert!(clear_cache(Path::new(r"C:\"), &data, None).is_err());

        let freed = clear_cache(&cache, &data, None).unwrap();
        assert_eq!(freed, 64);
        assert!(!cache.join("shaders").exists());
        assert!(cache.join("custom_keep").join("keep.txt").is_file());
        assert!(data.join("save.dat").is_file());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zip_extractor_reads_selected_entries() {
        let zip = make_store_zip(&[
            ("build/native/bin/x64/D3D12Core.dll", b"core_bytes"),
            ("other/ignored.txt", b"nope"),
        ]);
        let extracted =
            extract_zip_entries(&zip, &["build/native/bin/x64/d3d12core.dll"]).unwrap();
        assert_eq!(
            extracted.get("build/native/bin/x64/d3d12core.dll").map(Vec::as_slice),
            Some(b"core_bytes".as_slice())
        );
        assert_eq!(extracted.len(), 1);
    }

    #[test]
    fn exit_code_classification_covers_known_crashes() {
        assert_eq!(classify_exit_code(0), ExitDiagnosis::Clean);
        assert_eq!(classify_exit_code(-2005270523), ExitDiagnosis::DeviceRemoved);
        assert_eq!(classify_exit_code(-1073741819), ExitDiagnosis::AccessViolation);
        assert_eq!(classify_exit_code(-1073740791), ExitDiagnosis::WaterTarget);
        assert_eq!(classify_exit_code(-2147483645), ExitDiagnosis::Breakpoint);
        assert_eq!(format_exit_hex(-2005270523), "0x887A0005");
    }
}
