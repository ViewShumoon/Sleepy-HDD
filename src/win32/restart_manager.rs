//! Restart Manager 占用进程查询（DESIGN.md §2.3 锁定失败时报告"谁阻止了休眠"）。
//! best-effort：任何一步失败都返回空列表，绝不中断主流程。

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
use windows_sys::Win32::System::RestartManager::{
    CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmEndSession, RmGetList, RmRegisterResources,
    RmStartSession,
};
use windows_sys::core::PCWSTR;

use super::to_wide_null;

/// 列出正占用该卷的进程名（`strAppName`，空名跳过）。
pub fn get_occupying_processes(volume_path: &str) -> Vec<String> {
    let mut session = 0u32;
    let mut session_key = [0u16; (CCH_RM_SESSION_KEY + 1) as usize];
    let wide_path = to_wide_null(volume_path);

    // SAFETY: 全部为进程内缓冲；会话句柄在每条路径上成对 RmEndSession。
    unsafe {
        if RmStartSession(&mut session, 0, session_key.as_mut_ptr()) != ERROR_SUCCESS {
            return Vec::new();
        }
        let resources: [PCWSTR; 1] = [wide_path.as_ptr()];
        if RmRegisterResources(session, 1, resources.as_ptr(), 0, null(), 0, null())
            != ERROR_SUCCESS
        {
            RmEndSession(session);
            return Vec::new();
        }
        let mut needed = 0u32;
        let mut fetched = 0u32;
        let mut reasons = 0u32;
        let probe = RmGetList(session, &mut needed, &mut fetched, null_mut(), &mut reasons);
        if (probe != ERROR_SUCCESS && probe != ERROR_MORE_DATA) || needed == 0 {
            RmEndSession(session);
            return Vec::new();
        }
        let count = needed as usize;
        let mut infos: Vec<RM_PROCESS_INFO> = vec![RM_PROCESS_INFO::default(); count];
        fetched = 0;
        let fetch = RmGetList(
            session,
            &mut needed,
            &mut fetched,
            infos.as_mut_ptr(),
            &mut reasons,
        );
        RmEndSession(session);
        if fetch != ERROR_SUCCESS {
            return Vec::new();
        }
        let take = (fetched as usize).min(count);
        collect_process_names(&infos[..take])
    }
}

/// 从 `RM_PROCESS_INFO` 数组解码非空应用名（纯函数，便于测试）。
pub fn collect_process_names(infos: &[RM_PROCESS_INFO]) -> Vec<String> {
    infos
        .iter()
        .map(|info| decode_utf16(&info.strAppName))
        .filter(|name| !name.is_empty())
        .collect()
}

fn decode_utf16(units: &[u16]) -> String {
    let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end]).trim().to_string()
}

#[cfg(test)]
mod tests {
    use std::mem::size_of;

    use super::*;

    fn info_with_app_name(name: &str) -> RM_PROCESS_INFO {
        let mut info = RM_PROCESS_INFO::default();
        for (index, unit) in name.encode_utf16().enumerate() {
            if index >= info.strAppName.len() - 1 {
                break;
            }
            info.strAppName[index] = unit;
        }
        info
    }

    #[test]
    fn collect_process_names_decodes_and_skips_empty_entries() {
        let infos = [
            info_with_app_name("notepad"),
            RM_PROCESS_INFO::default(),
            info_with_app_name("Explorer"),
        ];
        assert_eq!(
            collect_process_names(&infos),
            vec!["notepad".to_string(), "Explorer".to_string()]
        );
    }

    #[test]
    fn collect_process_names_handles_no_entries() {
        assert!(collect_process_names(&[]).is_empty());
    }

    #[test]
    fn rm_struct_sizes_match_windows_abi() {
        // RM_UNIQUE_PROCESS(12) + strAppName 256*2 + strServiceShortName 64*2 + 4 个 4 字节字段。
        assert_eq!(size_of::<RM_PROCESS_INFO>(), 12 + 512 + 128 + 16);
        assert_eq!(CCH_RM_SESSION_KEY, 32);
    }
}
