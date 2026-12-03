use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::open_physical_drive;

/// `IOCTL_ATA_PASS_THROUGH_DIRECT = CTL_CODE(FILE_DEVICE_CONTROLLER, 0x40C, BUFFERED, READ|WRITE)`.
pub const IOCTL_ATA_PASS_THROUGH_DIRECT: u32 = 0x0004_D030;

/// ATA 命令常量（ADR-0001：停转只用 `0xE0`，绝不使用 `SLEEP (0xE6)`）。
pub const ATA_COMMAND_IDENTIFY_DEVICE: u8 = 0xEC;
pub const ATA_COMMAND_CACHE_FLUSH_EXT: u8 = 0xE7;
pub const ATA_COMMAND_STANDBY_IMMEDIATE: u8 = 0xE0;
pub const ATA_DEVICE_HEAD_A0: u8 = 0xA0;

/// `ATA_FLAGS_DATA_IN` | `ATA_FLAGS_USE_DMA`
pub const ATA_FLAGS_DATA_IN: u16 = 0x02;
pub const ATA_FLAGS_USE_DMA: u16 = 0x10;

pub const IDENTIFY_DATA_LENGTH: usize = 512;
pub const IDENTIFY_WORD_189_BYTE_OFFSET: usize = 378;
pub const ROTATION_RATE_NON_ROTATING: u16 = 1;
pub const ROTATION_RATE_RPM_THRESHOLD: u16 = 0x0400;

/// Win32 `ATA_PASS_THROUGH_DIRECT`（x64 48 字节，`reserved_as_ulong` 后隐式填充 4 字节对齐 `data_buffer`）。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AtaPassThroughDirect {
    pub length: u16,
    pub ata_flags: u16,
    pub path_id: u8,
    pub target_id: u8,
    pub lun: u8,
    pub reserved_as_uchar: u8,
    pub data_transfer_length: u32,
    pub time_out_value: u32,
    pub reserved_as_ulong: u32,
    pub data_buffer: *mut c_void,
    pub previous_task_file: [u8; 8],
    pub current_task_file: [u8; 8],
}

impl Default for AtaPassThroughDirect {
    fn default() -> Self {
        Self {
            length: size_of::<Self>() as u16,
            ata_flags: 0,
            path_id: 0,
            target_id: 0,
            lun: 0,
            reserved_as_uchar: 0,
            data_transfer_length: 0,
            time_out_value: 0,
            reserved_as_ulong: 0,
            data_buffer: null_mut(),
            previous_task_file: [0; 8],
            current_task_file: [0; 8],
        }
    }
}

pub fn build_identify_device_command(data_buffer: *mut c_void) -> AtaPassThroughDirect {
    let mut cmd = AtaPassThroughDirect {
        ata_flags: ATA_FLAGS_DATA_IN | ATA_FLAGS_USE_DMA,
        data_transfer_length: IDENTIFY_DATA_LENGTH as u32,
        time_out_value: 2,
        data_buffer,
        ..Default::default()
    };
    cmd.current_task_file[5] = ATA_DEVICE_HEAD_A0;
    cmd.current_task_file[6] = ATA_COMMAND_IDENTIFY_DEVICE;
    cmd
}

pub fn build_flush_write_cache_command() -> AtaPassThroughDirect {
    build_no_data_command(ATA_COMMAND_CACHE_FLUSH_EXT)
}

pub fn build_standby_immediate_command() -> AtaPassThroughDirect {
    build_no_data_command(ATA_COMMAND_STANDBY_IMMEDIATE)
}

fn build_no_data_command(command: u8) -> AtaPassThroughDirect {
    debug_assert_ne!(
        command, 0xE6,
        "SLEEP (0xE6) must never be sent per ADR-0001"
    );
    let mut cmd = AtaPassThroughDirect {
        ata_flags: 0,
        data_transfer_length: 0,
        time_out_value: 5,
        data_buffer: null_mut(),
        ..Default::default()
    };
    cmd.current_task_file[5] = ATA_DEVICE_HEAD_A0;
    cmd.current_task_file[6] = command;
    cmd
}

/// 解析 IDENTIFY DEVICE word 189（字节偏移 378..380）转速字段：
/// - `1` -> `Some(false)`（非旋转 SSD）
/// - `> 0x0400` -> `Some(true)`（机械盘 RPM）
/// - `0` 或其余保留值 -> `None`（由调用方走 `StorageDeviceSeekPenaltyProperty` 兜底）
pub fn parse_identify_rotation_rate(identify_data: &[u8]) -> Option<bool> {
    if identify_data.len() < IDENTIFY_WORD_189_BYTE_OFFSET + 2 {
        return None;
    }
    let rotation_rate = u16::from_le_bytes([
        identify_data[IDENTIFY_WORD_189_BYTE_OFFSET],
        identify_data[IDENTIFY_WORD_189_BYTE_OFFSET + 1],
    ]);
    if rotation_rate == ROTATION_RATE_NON_ROTATING {
        Some(false)
    } else if rotation_rate > ROTATION_RATE_RPM_THRESHOLD {
        Some(true)
    } else {
        None
    }
}

/// 向物理盘同步发送 `IDENTIFY DEVICE (0xEC)`，返回 512 字节响应。
pub fn try_identify_device(disk_number: u32) -> Option<[u8; IDENTIFY_DATA_LENGTH]> {
    let handle = open_physical_drive(disk_number, GENERIC_READ | GENERIC_WRITE)?;
    let mut identify_data = [0u8; IDENTIFY_DATA_LENGTH];
    let mut cmd = build_identify_device_command(identify_data.as_mut_ptr().cast());
    let mut bytes_returned = 0u32;
    let struct_size = size_of::<AtaPassThroughDirect>() as u32;

    // SAFETY: `handle` is valid, `cmd` is 48-byte `ATA_PASS_THROUGH_DIRECT`, and `cmd.data_buffer`
    // points to `identify_data` (512 bytes) which stays alive for the synchronous `DeviceIoControl`.
    let ok = unsafe {
        DeviceIoControl(
            handle.raw(),
            IOCTL_ATA_PASS_THROUGH_DIRECT,
            (&raw mut cmd).cast(),
            struct_size,
            (&raw mut cmd).cast(),
            struct_size,
            &mut bytes_returned,
            null_mut(),
        )
    };
    if ok != 0 { Some(identify_data) } else { None }
}

pub fn probe_ata_pass_through(disk_number: u32) -> bool {
    try_identify_device(disk_number).is_some()
}

pub fn flush_write_cache(disk_number: u32) -> bool {
    send_ata_no_data_command(disk_number, build_flush_write_cache_command())
}

pub fn standby_immediate(disk_number: u32) -> bool {
    send_ata_no_data_command(disk_number, build_standby_immediate_command())
}

fn send_ata_no_data_command(disk_number: u32, mut cmd: AtaPassThroughDirect) -> bool {
    let Some(handle) = open_physical_drive(disk_number, GENERIC_READ | GENERIC_WRITE) else {
        return false;
    };
    let mut bytes_returned = 0u32;
    let struct_size = size_of::<AtaPassThroughDirect>() as u32;
    // SAFETY: `handle` is valid and `cmd` has `data_buffer == null` and `data_transfer_length == 0`.
    unsafe {
        DeviceIoControl(
            handle.raw(),
            IOCTL_ATA_PASS_THROUGH_DIRECT,
            (&raw mut cmd).cast(),
            struct_size,
            (&raw mut cmd).cast(),
            struct_size,
            &mut bytes_returned,
            null_mut(),
        ) != 0
    }
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};

    use super::*;

    #[test]
    fn ata_pass_through_direct_matches_x64_windows_abi_layout() {
        assert_eq!(size_of::<AtaPassThroughDirect>(), 48);
        assert_eq!(offset_of!(AtaPassThroughDirect, length), 0);
        assert_eq!(offset_of!(AtaPassThroughDirect, ata_flags), 2);
        assert_eq!(offset_of!(AtaPassThroughDirect, path_id), 4);
        assert_eq!(offset_of!(AtaPassThroughDirect, target_id), 5);
        assert_eq!(offset_of!(AtaPassThroughDirect, lun), 6);
        assert_eq!(offset_of!(AtaPassThroughDirect, reserved_as_uchar), 7);
        assert_eq!(offset_of!(AtaPassThroughDirect, data_transfer_length), 8);
        assert_eq!(offset_of!(AtaPassThroughDirect, time_out_value), 12);
        assert_eq!(offset_of!(AtaPassThroughDirect, reserved_as_ulong), 16);
        assert_eq!(offset_of!(AtaPassThroughDirect, data_buffer), 24);
        assert_eq!(offset_of!(AtaPassThroughDirect, previous_task_file), 32);
        assert_eq!(offset_of!(AtaPassThroughDirect, current_task_file), 40);
    }

    #[test]
    fn ata_command_builders_configure_identify_flush_and_standby_without_sleep() {
        let mut buf = [0u8; 512];
        let identify = build_identify_device_command(buf.as_mut_ptr().cast());
        assert_eq!(identify.length as usize, 48);
        assert_eq!(identify.ata_flags, 0x02 | 0x10);
        assert_eq!(identify.data_transfer_length, 512);
        assert_eq!(identify.time_out_value, 2);
        assert_eq!(identify.data_buffer, buf.as_mut_ptr().cast());
        assert_eq!(identify.current_task_file[5], 0xA0);
        assert_eq!(identify.current_task_file[6], 0xEC);

        let flush = build_flush_write_cache_command();
        assert_eq!(flush.length as usize, 48);
        assert_eq!(flush.ata_flags, 0);
        assert_eq!(flush.data_transfer_length, 0);
        assert_eq!(flush.time_out_value, 5);
        assert!(flush.data_buffer.is_null());
        assert_eq!(flush.current_task_file[5], 0xA0);
        assert_eq!(flush.current_task_file[6], 0xE7);

        let standby = build_standby_immediate_command();
        assert_eq!(standby.length as usize, 48);
        assert_eq!(standby.ata_flags, 0);
        assert_eq!(standby.data_transfer_length, 0);
        assert_eq!(standby.time_out_value, 5);
        assert!(standby.data_buffer.is_null());
        assert_eq!(standby.current_task_file[5], 0xA0);
        assert_eq!(standby.current_task_file[6], 0xE0);
        assert_ne!(standby.current_task_file[6], 0xE6);
    }

    #[test]
    fn parse_identify_rotation_rate_classifies_word_189() {
        let mut data = [0u8; 512];
        // Word 189 == 0 -> unreported -> None
        assert_eq!(parse_identify_rotation_rate(&data), None);

        // Word 189 == 1 -> non-rotating SSD -> Some(false)
        data[378..380].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(parse_identify_rotation_rate(&data), Some(false));

        // Word 189 == 0x0400 -> reserved threshold -> None
        data[378..380].copy_from_slice(&0x0400u16.to_le_bytes());
        assert_eq!(parse_identify_rotation_rate(&data), None);

        // Word 189 == 0x0401 -> > 0x0400 -> rotating HDD -> Some(true)
        data[378..380].copy_from_slice(&0x0401u16.to_le_bytes());
        assert_eq!(parse_identify_rotation_rate(&data), Some(true));

        // Word 189 == 7200 RPM -> Some(true)
        data[378..380].copy_from_slice(&7200u16.to_le_bytes());
        assert_eq!(parse_identify_rotation_rate(&data), Some(true));

        // Short buffer -> None
        assert_eq!(parse_identify_rotation_rate(&data[..379]), None);
    }
}
