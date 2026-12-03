use std::mem::size_of;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::Storage::FileSystem::{FILE_BEGIN, ReadFile, SetFilePointerEx};
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    IOCTL_DISK_GET_LENGTH_INFO, IOCTL_STORAGE_GET_DEVICE_NUMBER, IOCTL_STORAGE_QUERY_PROPERTY,
    PropertyStandardQuery, STORAGE_DEVICE_NUMBER, StorageDeviceProperty,
    StorageDeviceSeekPenaltyProperty,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, REG_MULTI_SZ, REG_VALUE_TYPE, RegCloseKey,
    RegOpenKeyExW, RegQueryValueExW,
};
use windows_sys::Win32::System::SystemInformation::{GetSystemDirectoryW, GetWindowsDirectoryW};

use super::OwnedHandle;
use super::ata_pass_through::{parse_identify_rotation_rate, try_identify_device};
use super::open_physical_drive;
use super::to_wide_null;
use crate::core::devices::{DiskBusType, DiskDescriptor};

/// `FILE_DEVICE_DISK`（`STORAGE_DEVICE_NUMBER.DeviceType` 表示物理磁盘）。
pub(crate) const FILE_DEVICE_DISK: u32 = 7;

/// 探测 `\\.\PhysicalDrive0..=31` 的最大编号（含）。
pub const PHYSICAL_DRIVE_MAX_INDEX: u32 = 31;

/// `IOCTL_STORAGE_QUERY_PROPERTY` 输入缓冲固定 64 字节（部分驱动校验 `AdditionalParameters` 空间）。
pub const STORAGE_QUERY_INPUT_BUFFER_SIZE: usize = 64;
pub const STORAGE_QUERY_OUTPUT_BUFFER_SIZE: usize = 4096;

/// 构造 64 字节清零的 `STORAGE_PROPERTY_QUERY` 输入缓冲。
pub fn build_storage_property_query_buffer(property_id: u32) -> [u8; STORAGE_QUERY_INPUT_BUFFER_SIZE] {
    let mut buf = [0u8; STORAGE_QUERY_INPUT_BUFFER_SIZE];
    buf[0..4].copy_from_slice(&property_id.to_le_bytes());
    buf[4..8].copy_from_slice(&(PropertyStandardQuery as u32).to_le_bytes());
    buf
}

fn read_u32_le(buf: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn read_ascii_trimmed(buf: &[u8], offset: u32) -> String {
    if offset == 0 {
        return String::new();
    }
    let start = offset as usize;
    if start >= buf.len() {
        return String::new();
    }
    let slice = &buf[start..];
    let max_len = slice.len().min(256);
    let end = slice[..max_len]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(max_len);
    String::from_utf8_lossy(&slice[..end]).trim().to_string()
}

/// 解析 `STORAGE_DEVICE_DESCRIPTOR`：`BusType`(28)、`ProductId`(16, 回退 `VendorId` 12)、`SerialNumber`(24)。
pub fn parse_storage_device_descriptor(buf: &[u8]) -> Option<(DiskBusType, String, String)> {
    if buf.len() < 32 {
        return None;
    }
    let vendor_offset = read_u32_le(buf, 12)?;
    let product_offset = read_u32_le(buf, 16)?;
    let serial_offset = read_u32_le(buf, 24)?;
    let bus_raw = read_u32_le(buf, 28)?;

    let mut model = read_ascii_trimmed(buf, product_offset);
    if model.is_empty() {
        model = read_ascii_trimmed(buf, vendor_offset);
    }
    let serial = read_ascii_trimmed(buf, serial_offset);
    Some((DiskBusType::from_raw(bus_raw), model, serial))
}

/// 解析 `DEVICE_SEEK_PENALTY_DESCRIPTOR`：offset 8 为 `IncursSeekPenalty` 字节。
pub fn parse_seek_penalty_descriptor(buf: &[u8]) -> Option<bool> {
    buf.get(8).map(|&b| b != 0)
}

pub fn enumerate_disks() -> Vec<DiskDescriptor> {
    let mut disks = Vec::new();
    for disk_number in 0..=PHYSICAL_DRIVE_MAX_INDEX {
        if let Some(disk) = read_disk(disk_number) {
            disks.push(disk);
        }
    }
    disks
}

fn read_disk(disk_number: u32) -> Option<DiskDescriptor> {
    let handle = open_physical_drive(disk_number, 0)?;
    let (bus_type, model, serial_number) = query_device_property(handle.raw())?;

    let mut dev_num = STORAGE_DEVICE_NUMBER {
        DeviceType: 0,
        DeviceNumber: 0,
        PartitionNumber: 0,
    };
    let mut bytes_returned = 0u32;
    // SAFETY: `handle` is valid and `dev_num` is zero-initialized `STORAGE_DEVICE_NUMBER`.
    let ok = unsafe {
        DeviceIoControl(
            handle.raw(),
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            null_mut(),
            0,
            (&raw mut dev_num).cast(),
            size_of::<STORAGE_DEVICE_NUMBER>() as u32,
            &mut bytes_returned,
            null_mut(),
        ) != 0
    };
    if !ok || dev_num.DeviceType != FILE_DEVICE_DISK || dev_num.DeviceNumber != disk_number {
        return None;
    }

    Some(DiskDescriptor {
        disk_number,
        bus_type,
        model,
        serial_number,
        size_bytes: try_get_disk_length(disk_number),
    })
}

fn query_device_property(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<(DiskBusType, String, String)> {
    let query = build_storage_property_query_buffer(StorageDeviceProperty as u32);
    let mut out_buf = vec![0u8; STORAGE_QUERY_OUTPUT_BUFFER_SIZE];
    let mut bytes_returned = 0u32;

    // SAFETY: `handle` is valid, `query` is 64-byte zeroed input, `out_buf` is 4096 bytes.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            query.as_ptr().cast(),
            query.len() as u32,
            out_buf.as_mut_ptr().cast(),
            out_buf.len() as u32,
            &mut bytes_returned,
            null_mut(),
        ) != 0
    };
    if !ok {
        return None;
    }
    parse_storage_device_descriptor(&out_buf)
}

fn try_get_disk_length(disk_number: u32) -> u64 {
    let Some(handle) = open_physical_drive(disk_number, GENERIC_READ) else {
        return 0;
    };
    let mut length: i64 = 0;
    let mut bytes_returned = 0u32;
    // SAFETY: `handle` is valid and `length` is an 8-byte `GET_LENGTH_INFORMATION` buffer.
    let ok = unsafe {
        DeviceIoControl(
            handle.raw(),
            IOCTL_DISK_GET_LENGTH_INFO,
            null_mut(),
            0,
            (&raw mut length).cast(),
            size_of::<i64>() as u32,
            &mut bytes_returned,
            null_mut(),
        ) != 0
    };
    if ok && length >= 0 {
        length as u64
    } else {
        0
    }
}

/// 查询寻道惩罚：优先 ATA `IDENTIFY DEVICE` word 189 转速判断，未知时回退 `StorageDeviceSeekPenaltyProperty`。
pub fn get_seek_penalty(disk_number: u32) -> Option<bool> {
    if let Some(identify_data) = try_identify_device(disk_number)
        && let Some(is_hdd) = parse_identify_rotation_rate(&identify_data)
    {
        return Some(is_hdd);
    }
    try_get_seek_penalty_property(disk_number)
}

fn try_get_seek_penalty_property(disk_number: u32) -> Option<bool> {
    let handle = open_physical_drive(disk_number, 0)?;
    let query = build_storage_property_query_buffer(StorageDeviceSeekPenaltyProperty as u32);
    let mut out_buf = [0u8; 16];
    let mut bytes_returned = 0u32;

    // SAFETY: `handle` is valid, `query` is 64-byte input, `out_buf` is 16-byte `DEVICE_SEEK_PENALTY_DESCRIPTOR`.
    let ok = unsafe {
        DeviceIoControl(
            handle.raw(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            query.as_ptr().cast(),
            query.len() as u32,
            out_buf.as_mut_ptr().cast(),
            out_buf.len() as u32,
            &mut bytes_returned,
            null_mut(),
        ) != 0
    };
    if !ok {
        return None;
    }
    parse_seek_penalty_descriptor(&out_buf)
}

// ---------------------------------------------------------------------------
// 受限判定：启动/系统盘符、页面文件路径、动态盘/Storage Spaces 分区探测
// （DESIGN.md §2.1 / legacy-exploration.md §2.3）
// ---------------------------------------------------------------------------

const SECTOR_SIZE: usize = 512;
const MBR_SIGNATURE_OFFSET: usize = 510;
const MBR_PARTITION_TABLE_OFFSET: usize = 0x1BE;
const MBR_PARTITION_ENTRY_SIZE: usize = 16;
const MBR_PARTITION_TYPE_OFFSET: usize = 4;
const MBR_PARTITION_COUNT: usize = 4;
/// MBR 分区类型 `0x42` = Windows LDM（动态盘 / Storage Spaces）。
pub const MBR_PARTITION_TYPE_LDM: u8 = 0x42;
/// MBR 分区类型 `0xEE` = GPT 保护性 MBR。
pub const MBR_PARTITION_TYPE_GPT_PROTECTIVE: u8 = 0xEE;
const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";
const GPT_ENTRY_COUNT_OFFSET: usize = 80;
const GPT_ENTRY_SIZE_OFFSET: usize = 84;
pub const GPT_MAX_ENTRIES: u32 = 1024;
pub const GPT_MIN_ENTRY_SIZE: u32 = 16;
pub const GPT_MAX_ENTRY_SIZE: u32 = 4096;

/// 把 GUID 文本形式按 Windows 内存字节序（前 3 组小端）转为 16 字节。
pub const fn guid_bytes_le(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> [u8; 16] {
    let d1 = data1.to_le_bytes();
    let d2 = data2.to_le_bytes();
    let d3 = data3.to_le_bytes();
    let d4 = data4;
    [
        d1[0], d1[1], d1[2], d1[3], d2[0], d2[1], d3[0], d3[1], d4[0], d4[1], d4[2], d4[3], d4[4],
        d4[5], d4[6], d4[7],
    ]
}

/// 动态盘 / Storage Spaces 的特殊 GPT 分区类型 GUID（LDM metadata / LDM data / MSFT Space）。
pub const SPECIAL_PARTITION_GUIDS: [[u8; 16]; 3] = [
    guid_bytes_le(
        0xAF9B_60A0,
        0x141F,
        0x4C4B,
        [0xA6, 0x49, 0x3F, 0xB3, 0xF3, 0x72, 0x1B, 0x3C],
    ),
    guid_bytes_le(
        0x5808_C8AA,
        0x7E8F,
        0x42E0,
        [0x85, 0xD2, 0xE1, 0xE9, 0x0A, 0x24, 0xCD, 0x2B],
    ),
    guid_bytes_le(
        0xE8D3_AA94,
        0x01F7,
        0x4BF0,
        [0x9A, 0x5C, 0x5F, 0xEB, 0x14, 0xE6, 0xE7, 0xA4],
    ),
];

/// MBR 扇区解析结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MbrKind {
    /// 无有效 55AA 签名，无法判定。
    Invalid,
    /// 常规分区（非 LDM、非 GPT 保护）。
    Other,
    /// 含 LDM 分区类型 0x42（动态盘 / Storage Spaces）。
    DynamicLdm,
    /// GPT 保护性 MBR（需继续检查 GPT 分区表）。
    GptProtective,
}

/// 检查 MBR 扇区 4 个分区表项的类型字节（entry+4）。
pub fn inspect_mbr_partition_table(mbr: &[u8]) -> MbrKind {
    if mbr.len() < SECTOR_SIZE
        || mbr[MBR_SIGNATURE_OFFSET] != 0x55
        || mbr[MBR_SIGNATURE_OFFSET + 1] != 0xAA
    {
        return MbrKind::Invalid;
    }
    let mut gpt_protective = false;
    for index in 0..MBR_PARTITION_COUNT {
        let kind =
            mbr[MBR_PARTITION_TABLE_OFFSET + index * MBR_PARTITION_ENTRY_SIZE
                + MBR_PARTITION_TYPE_OFFSET];
        if kind == MBR_PARTITION_TYPE_LDM {
            return MbrKind::DynamicLdm;
        }
        if kind == MBR_PARTITION_TYPE_GPT_PROTECTIVE {
            gpt_protective = true;
        }
    }
    if gpt_protective {
        MbrKind::GptProtective
    } else {
        MbrKind::Other
    }
}

/// GPT 头中分区条目数组的定位信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GptHeaderInfo {
    pub entry_lba: u64,
    pub entry_count: u32,
    pub entry_size: u32,
}

/// 解析 GPT 头扇区（LBA 1）：签名 + 条目数组 LBA/数量/大小。
pub fn parse_gpt_header(header: &[u8]) -> Option<GptHeaderInfo> {
    if header.len() < GPT_ENTRY_SIZE_OFFSET + 4 || &header[0..8] != GPT_SIGNATURE {
        return None;
    }
    let entry_lba = u64::from_le_bytes(header[72..80].try_into().ok()?);
    let entry_count = u32::from_le_bytes(header[GPT_ENTRY_COUNT_OFFSET..84].try_into().ok()?);
    let entry_size = u32::from_le_bytes(header[GPT_ENTRY_SIZE_OFFSET..88].try_into().ok()?);
    if entry_count == 0
        || entry_count > GPT_MAX_ENTRIES
        || !(GPT_MIN_ENTRY_SIZE..=GPT_MAX_ENTRY_SIZE).contains(&entry_size)
    {
        return None;
    }
    Some(GptHeaderInfo {
        entry_lba,
        entry_count,
        entry_size,
    })
}

/// 分区条目数组中是否含特殊 GPT 分区 GUID（每条目首 16 字节为类型 GUID）。
pub fn has_special_gpt_partition_in_entries(
    entries: &[u8],
    entry_count: usize,
    entry_size: usize,
) -> bool {
    if entry_size < 16 {
        return false;
    }
    (0..entry_count).any(|index| {
        let start = index * entry_size;
        entries
            .get(start..start + 16)
            .is_some_and(|guid| SPECIAL_PARTITION_GUIDS.iter().any(|special| special == guid))
    })
}

/// 从系统目录 / Windows 目录路径提取大写盘符并去重（`\\server\share` 等被忽略）。
pub fn collect_boot_system_drive_letters(paths: &[Option<String>]) -> Vec<String> {
    let mut letters: Vec<String> = Vec::new();
    for path in paths.iter().flatten() {
        let mut chars = path.chars();
        let (Some(first), Some(second)) = (chars.next(), chars.next()) else {
            continue;
        };
        if !first.is_ascii_alphabetic() || second != ':' {
            continue;
        }
        let letter = first.to_ascii_uppercase().to_string();
        if !letters.contains(&letter) {
            letters.push(letter);
        }
    }
    letters
}

/// 读取 `GetSystemDirectoryW` / `GetWindowsDirectoryW`，提取启动/系统卷盘符。
pub fn boot_system_drive_letters() -> Vec<String> {
    collect_boot_system_drive_letters(&[
        query_directory(GetSystemDirectoryW),
        query_directory(GetWindowsDirectoryW),
    ])
}

fn query_directory(get_dir: unsafe extern "system" fn(*mut u16, u32) -> u32) -> Option<String> {
    let mut buf = [0u16; 261];
    // SAFETY: `buf` 是 261 项 UTF-16 缓冲区，与 API 约定一致。
    let written = unsafe { get_dir(buf.as_mut_ptr(), buf.len() as u32) };
    if written == 0 || written as usize > buf.len() {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..written as usize]))
}

/// 解析 `REG_MULTI_SZ`（UTF-16LE）页面文件列表：逐项 trim → 环境变量展开 →
/// 剥离 `\??\` 前缀 → 取第一个空白分隔 token；空项跳过。
pub fn parse_paging_files_multi_sz(raw: &[u8], expand: impl Fn(&str) -> String) -> Vec<String> {
    if !raw.len().is_multiple_of(2) {
        return Vec::new();
    }
    let units: Vec<u16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let mut paths = Vec::new();
    for entry in utf16_split_multi_sz(&units) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let expanded = expand(trimmed);
        let stripped = strip_nt_device_prefix(expanded.trim());
        if let Some(token) = stripped.split_whitespace().next() {
            let token = token.to_string();
            if !token.is_empty() {
                paths.push(token);
            }
        }
    }
    paths
}

fn utf16_split_multi_sz(units: &[u16]) -> Vec<String> {
    let mut entries = Vec::new();
    let mut current: Vec<u16> = Vec::new();
    for &unit in units {
        if unit == 0 {
            entries.push(String::from_utf16_lossy(&current));
            current.clear();
        } else {
            current.push(unit);
        }
    }
    if !current.is_empty() {
        entries.push(String::from_utf16_lossy(&current));
    }
    entries
}

/// 剥离 NT 设备路径前缀 `\??\`。
pub fn strip_nt_device_prefix(path: &str) -> &str {
    path.strip_prefix(r"\??\").unwrap_or(path)
}

/// 经 `ExpandEnvironmentStringsW` 展开 `%VAR%`；失败时原样返回。
pub fn expand_env_vars(input: &str) -> String {
    let wide = to_wide_null(input);
    let mut buf = vec![0u16; 4096];
    loop {
        // SAFETY: 输入输出均为进程内 UTF-16 缓冲，长度按 API 约定传入。
        let written =
            unsafe { ExpandEnvironmentStringsW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if written == 0 {
            return input.to_string();
        }
        // written 含结尾 NUL；超出缓冲时按返回值扩容重试。
        if written as usize > buf.len() {
            buf = vec![0u16; written as usize];
            continue;
        }
        return String::from_utf16_lossy(&buf[..written as usize - 1]);
    }
}

const PAGING_FILES_SUBKEY: &str =
    r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management";

/// 读取 `HKLM\...\Memory Management\PagingFiles`（REG_MULTI_SZ）并解析为路径列表。
pub fn pagefile_paths() -> Vec<String> {
    let Some(raw) = query_paging_files_reg_multi_sz() else {
        return Vec::new();
    };
    parse_paging_files_multi_sz(&raw, expand_env_vars)
}

fn query_paging_files_reg_multi_sz() -> Option<Vec<u8>> {
    let subkey = to_wide_null(PAGING_FILES_SUBKEY);
    let value_name = to_wide_null("PagingFiles");
    let mut hkey: HKEY = null_mut();
    let mut value_type: REG_VALUE_TYPE = 0;
    let mut size: u32 = 0;
    // SAFETY: 常规注册表读序列；句柄在函数内成对关闭。
    unsafe {
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        ) != 0
        {
            return None;
        }
        let probe = RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            null_mut(),
            &mut value_type,
            null_mut(),
            &mut size,
        );
        if probe != 0 || size == 0 || value_type != REG_MULTI_SZ {
            RegCloseKey(hkey);
            return None;
        }
        let mut buffer = vec![0u8; size as usize];
        let read = RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            null_mut(),
            &mut value_type,
            buffer.as_mut_ptr(),
            &mut size,
        );
        RegCloseKey(hkey);
        if read != 0 {
            return None;
        }
        buffer.truncate(size as usize);
        Some(buffer)
    }
}

/// 从物理盘 `offset` 处读取 `len` 字节（MBR / GPT 扇区解析用）。
fn read_disk_bytes(handle: &OwnedHandle, offset: u64, len: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; len];
    // SAFETY: `handle` 有效；SetFilePointerEx + ReadFile 是文档化的顺序读模式。
    unsafe {
        if SetFilePointerEx(
            handle.raw(),
            offset.min(i64::MAX as u64) as i64,
            null_mut(),
            FILE_BEGIN,
        ) == 0
        {
            return None;
        }
        let mut read = 0u32;
        if ReadFile(handle.raw(), buf.as_mut_ptr(), len as u32, &mut read, null_mut()) == 0 {
            return None;
        }
        if (read as usize) < len {
            return None;
        }
    }
    Some(buf)
}

/// 判定动态盘 / Storage Spaces 成员：MBR `0x42` 或 GPT 特殊分区 GUID；读取失败不误报。
pub fn is_dynamic_or_spaces_member(disk_number: u32) -> bool {
    let Some(handle) = open_physical_drive(disk_number, GENERIC_READ) else {
        return false;
    };
    let Some(mbr) = read_disk_bytes(&handle, 0, SECTOR_SIZE) else {
        return false;
    };
    match inspect_mbr_partition_table(&mbr) {
        MbrKind::DynamicLdm => true,
        MbrKind::GptProtective => {
            let Some(header) = read_disk_bytes(&handle, SECTOR_SIZE as u64, SECTOR_SIZE) else {
                return false;
            };
            let Some(info) = parse_gpt_header(&header) else {
                return false;
            };
            let entries_len = info.entry_count as usize * info.entry_size as usize;
            let Some(entries) =
                read_disk_bytes(&handle, info.entry_lba * SECTOR_SIZE as u64, entries_len)
            else {
                return false;
            };
            has_special_gpt_partition_in_entries(
                &entries,
                info.entry_count as usize,
                info.entry_size as usize,
            )
        }
        MbrKind::Invalid | MbrKind::Other => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::devices::DiskBusType;

    #[test]
    fn storage_property_query_buffer_is_64_zeroed_bytes_with_header() {
        let buf = build_storage_property_query_buffer(7);
        assert_eq!(buf.len(), 64);
        assert_eq!(&buf[0..4], &7u32.to_le_bytes());
        assert_eq!(&buf[4..8], &0u32.to_le_bytes());
        assert!(buf[8..].iter().all(|&b| b == 0));
    }

    #[test]
    fn parse_storage_device_descriptor_extracts_bus_model_and_serial() {
        let mut buf = vec![0u8; 128];
        // VendorIdOffset = 40, ProductIdOffset = 52, SerialNumberOffset = 76, BusType = 11 (Sata)
        buf[12..16].copy_from_slice(&40u32.to_le_bytes());
        buf[16..20].copy_from_slice(&52u32.to_le_bytes());
        buf[24..28].copy_from_slice(&76u32.to_le_bytes());
        buf[28..32].copy_from_slice(&11u32.to_le_bytes());
        buf[40..48].copy_from_slice(b"Seagate\0");
        buf[52..72].copy_from_slice(b"  ST1000DM010-2EP1 \0");
        buf[76..86].copy_from_slice(b" ZAVR1ABC\0");

        let (bus, model, serial) = parse_storage_device_descriptor(&buf).expect("valid descriptor");
        assert_eq!(bus, DiskBusType::Sata);
        assert_eq!(model, "ST1000DM010-2EP1");
        assert_eq!(serial, "ZAVR1ABC");
    }

    #[test]
    fn parse_storage_device_descriptor_falls_back_to_vendor_and_handles_short_buf() {
        let mut buf = vec![0u8; 64];
        buf[12..16].copy_from_slice(&36u32.to_le_bytes());
        buf[16..20].copy_from_slice(&0u32.to_le_bytes());
        buf[24..28].copy_from_slice(&999u32.to_le_bytes()); // out of bounds
        buf[28..32].copy_from_slice(&3u32.to_le_bytes()); // Ata
        buf[36..44].copy_from_slice(b"WDC    \0");

        let (bus, model, serial) = parse_storage_device_descriptor(&buf).expect("valid fallback");
        assert_eq!(bus, DiskBusType::Ata);
        assert_eq!(model, "WDC");
        assert_eq!(serial, "");

        assert_eq!(parse_storage_device_descriptor(&buf[..31]), None);
    }

    #[test]
    fn parse_seek_penalty_descriptor_reads_byte_at_offset_8() {
        let mut buf = [0u8; 16];
        buf[0..4].copy_from_slice(&8u32.to_le_bytes());
        buf[4..8].copy_from_slice(&12u32.to_le_bytes());
        buf[8] = 1;
        assert_eq!(parse_seek_penalty_descriptor(&buf), Some(true));

        buf[8] = 0;
        assert_eq!(parse_seek_penalty_descriptor(&buf), Some(false));

        assert_eq!(parse_seek_penalty_descriptor(&buf[..8]), None);
    }

    #[test]
    fn collect_boot_system_drive_letters_extracts_and_deduplicates_uppercase() {
        let letters = collect_boot_system_drive_letters(&[
            Some(r"c:\Windows\system32".to_string()),
            Some(r"C:\Windows".to_string()),
            Some(r"d:\AltSys".to_string()),
            Some(r"\\server\share".to_string()),
            None,
        ]);
        assert_eq!(letters, vec!["C", "D"]);
    }

    #[test]
    fn parse_paging_files_multi_sz_expands_strips_prefix_and_takes_first_token() {
        let entries = [
            r"\??\c:\pagefile.sys 0 0",
            r"  %SystemDrive%\swapfile.sys	256 1024  ",
            r"\Device\HarddiskVolume7\pagefile.sys 1024 2048",
            r"?:\pagefile.sys",
            "",
        ];
        let mut utf16_units: Vec<u16> = Vec::new();
        for entry in entries {
            utf16_units.extend(entry.encode_utf16());
            utf16_units.push(0);
        }
        utf16_units.push(0);
        let raw_bytes: Vec<u8> = utf16_units
            .into_iter()
            .flat_map(|u| u.to_le_bytes())
            .collect();

        let parsed = parse_paging_files_multi_sz(&raw_bytes, |s| {
            s.replace("%SystemDrive%", "D:")
        });
        assert_eq!(
            parsed,
            vec![
                r"c:\pagefile.sys",
                r"D:\swapfile.sys",
                r"\Device\HarddiskVolume7\pagefile.sys",
                r"?:\pagefile.sys",
            ]
        );
    }

    #[test]
    fn expand_env_vars_expands_windows_environment_variables() {
        let expanded = expand_env_vars(r"%SystemRoot%\System32");
        assert!(!expanded.contains("%SystemRoot%"));
        assert!(expanded.to_ascii_lowercase().ends_with(r"\system32"));
    }

    #[test]
    fn special_gpt_guids_use_windows_little_endian_byte_order() {
        // AF9B60A0-141F-4C4B-A649-3FB3F3721B3C (Microsoft LDM metadata)
        assert_eq!(
            SPECIAL_PARTITION_GUIDS[0],
            [
                0xA0, 0x60, 0x9B, 0xAF, 0x1F, 0x14, 0x4B, 0x4C, 0xA6, 0x49, 0x3F, 0xB3, 0xF3, 0x72,
                0x1B, 0x3C
            ]
        );
        // 5808C8AA-7E8F-42E0-85D2-E1E90A24CD2B (Microsoft LDM data)
        assert_eq!(
            SPECIAL_PARTITION_GUIDS[1],
            [
                0xAA, 0xC8, 0x08, 0x58, 0x8F, 0x7E, 0xE0, 0x42, 0x85, 0xD2, 0xE1, 0xE9, 0x0A, 0x24,
                0xCD, 0x2B
            ]
        );
        // E8D3AA94-01F7-4BF0-9A5C-5FEB14E6E7A4 (MSFT Space metadata)
        assert_eq!(
            SPECIAL_PARTITION_GUIDS[2],
            [
                0x94, 0xAA, 0xD3, 0xE8, 0xF7, 0x01, 0xF0, 0x4B, 0x9A, 0x5C, 0x5F, 0xEB, 0x14, 0xE6,
                0xE7, 0xA4
            ]
        );
    }

    #[test]
    fn mbr_and_gpt_parsing_detects_ldm_and_storage_spaces_members() {
        let mut mbr = [0u8; 512];
        // Invalid boot signature
        mbr[0x1BE + 4] = 0x42;
        assert_eq!(inspect_mbr_partition_table(&mbr), MbrKind::Invalid);

        // Valid signature + MBR LDM 0x42 in entry 1
        mbr = [0u8; 512];
        mbr[510] = 0x55;
        mbr[511] = 0xAA;
        mbr[0x1BE + 16 + 4] = 0x42;
        assert_eq!(inspect_mbr_partition_table(&mbr), MbrKind::DynamicLdm);

        // Valid signature + normal NTFS 0x07
        mbr[0x1BE + 16 + 4] = 0x07;
        assert_eq!(inspect_mbr_partition_table(&mbr), MbrKind::Other);

        // Valid signature + GPT protective 0xEE
        mbr[0x1BE + 4] = 0xEE;
        assert_eq!(inspect_mbr_partition_table(&mbr), MbrKind::GptProtective);

        // GPT header parsing
        let mut gpt_header = [0u8; 512];
        assert_eq!(parse_gpt_header(&gpt_header), None);
        gpt_header[0..8].copy_from_slice(b"EFI PART");
        gpt_header[72..80].copy_from_slice(&2u64.to_le_bytes());
        gpt_header[80..84].copy_from_slice(&128u32.to_le_bytes());
        gpt_header[84..88].copy_from_slice(&128u32.to_le_bytes());
        assert_eq!(
            parse_gpt_header(&gpt_header),
            Some(GptHeaderInfo {
                entry_lba: 2,
                entry_count: 128,
                entry_size: 128,
            })
        );

        // Partition entries: Basic Data GUID only -> false
        let basic_data_guid = guid_bytes_le(
            0xEBD0_A0A2,
            0xB9E5,
            0x4433,
            [0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7],
        );
        let mut entries = vec![0u8; 128 * 4];
        entries[0..16].copy_from_slice(&basic_data_guid);
        assert!(!has_special_gpt_partition_in_entries(&entries, 4, 128));

        // Entry 2 has MSFT Space metadata GUID -> true
        entries[2 * 128..2 * 128 + 16].copy_from_slice(&SPECIAL_PARTITION_GUIDS[2]);
        assert!(has_special_gpt_partition_in_entries(&entries, 4, 128));
    }
}
