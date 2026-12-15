//! Async EM100 device access.
//!
//! This is the only device implementation. Native code drives the futures
//! with futures_lite::future::block_on; browsers await them on the JS loop.

use crate::chips::{ChipDatabase, ChipDesc};
use crate::error::{Error, Result};
use crate::protocol::{chip as chip_command, fpga::Register};
use crate::system::{self, GetVoltageChannel, LedState};
use crate::usb;
use nusb::transfer::{Bulk, In, Out};
use nusb::{Endpoint, Interface};

/// EM100 USB Vendor ID
pub const VENDOR_ID: u16 = 0x04b4;
/// EM100 USB Product ID
pub const PRODUCT_ID: u16 = 0x1235;

/// On-board SPI flash of the EM100Pro and EM100Pro-G2 (Micron M25P16).
pub(crate) const SPI_FLASH_M25P16: u32 = 0x202015;
/// On-board SPI flash of the EM100Pro-G3 (Macronix MX77L12850F).
pub(crate) const SPI_FLASH_MX77L12850F: u32 = 0xc27518;

/// Hardware versions
///
/// The raw hardware version byte read from the device is kept separately
/// in [`Em100::hw_version_raw`]: the EM100Pro-G3 is not identified by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwVersion {
    /// Early EM100Pro (hardware version 0xff)
    Em100ProEarly,
    /// EM100Pro (hardware version 0x04)
    Em100Pro,
    /// EM100Pro-G2 (hardware version 0x06)
    Em100ProG2,
    /// EM100Pro-G3 (identified by its MX77L12850F on-board SPI flash)
    Em100ProG3,
    /// Unknown hardware version
    Unknown,
}

impl HwVersion {
    /// Identify the hardware from its on-board SPI flash ID and the
    /// hardware version byte stored in that flash.
    ///
    /// The EM100Pro-G3 is the only model with an MX77L12850F (as in
    /// coreboot's em100); its hardware version byte is not documented, so
    /// the flash ID takes precedence. Earlier models are told apart by the
    /// hardware version byte alone.
    pub fn detect(spi_flash_id: u32, hw_version: u8) -> Self {
        if spi_flash_id == SPI_FLASH_MX77L12850F {
            HwVersion::Em100ProG3
        } else {
            HwVersion::from(hw_version)
        }
    }
}

impl From<u8> for HwVersion {
    fn from(v: u8) -> Self {
        match v {
            0xff => HwVersion::Em100ProEarly,
            0x04 => HwVersion::Em100Pro,
            0x06 => HwVersion::Em100ProG2,
            _ => HwVersion::Unknown,
        }
    }
}

impl std::fmt::Display for HwVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HwVersion::Em100ProEarly => write!(f, "EM100Pro (early)"),
            HwVersion::Em100Pro => write!(f, "EM100Pro"),
            HwVersion::Em100ProG2 => write!(f, "EM100Pro-G2"),
            HwVersion::Em100ProG3 => write!(f, "EM100Pro-G3"),
            HwVersion::Unknown => write!(f, "Unknown"),
        }
    }
}

/// Hold pin states
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HoldPinState {
    #[default]
    Float = 0x2,
    Low = 0x0,
    Input = 0x3,
}

impl std::str::FromStr for HoldPinState {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.to_uppercase().as_str() {
            "FLOAT" => Ok(HoldPinState::Float),
            "LOW" => Ok(HoldPinState::Low),
            "INPUT" => Ok(HoldPinState::Input),
            _ => Err(Error::InvalidArgument(format!(
                "Invalid hold pin state: {}",
                s
            ))),
        }
    }
}

impl std::fmt::Display for HoldPinState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HoldPinState::Float => write!(f, "float"),
            HoldPinState::Low => write!(f, "low"),
            HoldPinState::Input => write!(f, "input"),
        }
    }
}

/// Device information structure
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub mcu_version: String,
    pub fpga_version: String,
    pub hw_version: HwVersion,
    /// Hardware version byte as stored on the device
    pub hw_version_raw: u8,
    pub serial: String,
    pub fpga_voltage: u16,
}

/// Voltage readings
#[derive(Debug, Clone, Copy)]
pub struct Voltages {
    pub v1_2: u32,
    pub e_vcc: u32,
    pub ref_plus: u32,
    pub ref_minus: u32,
    pub buffer_vcc: u32,
    pub trig_vcc: u32,
    pub rst_vcc: u32,
    pub v3_3: u32,
    pub buffer_v3_3: u32,
    pub v5: u32,
}

/// Debug information structure
#[derive(Debug, Clone)]
pub struct DebugInfo {
    pub voltages: Voltages,
    pub fpga_registers: [u16; 128],
}

/// Async EM100 device, shared by the CLI and the WebUSB UI.
pub struct Em100 {
    /// USB interface (held to keep the device claim alive)
    _interface: Interface,
    /// USB bulk OUT endpoint
    pub endpoint_out: Endpoint<Bulk, Out>,
    /// USB bulk IN endpoint
    pub endpoint_in: Endpoint<Bulk, In>,
    /// MCU firmware version
    pub mcu: u16,
    /// FPGA firmware version
    pub fpga: u16,
    /// Device serial number
    pub serial_no: u32,
    /// Hardware version
    pub hw_version: HwVersion,
    /// Hardware version byte as stored on the device
    pub hw_version_raw: u8,
    /// ID of the on-board SPI flash holding firmware and device info
    spi_flash_id: u32,
}

/// USB endpoint addresses
const ENDPOINT_OUT: u8 = 0x01;
const ENDPOINT_IN: u8 = 0x82;

impl Em100 {
    /// List all connected EM100 devices as (bus, address, serial) tuples.
    ///
    /// USB bus topology is not visible through WebUSB, so this is
    /// native-only; the browser UI uses the permission picker instead.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn list_devices() -> Result<Vec<(u8, u8, String)>> {
        let mut devices = Vec::new();
        for device in nusb::list_devices().await? {
            if device.vendor_id() != VENDOR_ID || device.product_id() != PRODUCT_ID {
                continue;
            }
            let bus = device.busnum();
            let addr = device.device_address();
            match Self::open_device(device).await {
                Ok(em100) => devices.push((bus, addr, em100.serial_string())),
                Err(_) => devices.push((bus, addr, "unknown".to_string())),
            }
        }
        Ok(devices)
    }

    /// Request access to an EM100 device via WebUSB permission prompt
    ///
    /// This must be called from a user gesture (e.g., button click) in the browser.
    #[cfg(target_arch = "wasm32")]
    pub async fn request_device() -> Result<nusb::DeviceInfo> {
        let selector = nusb::DeviceSelector::all().with_vid_pid(VENDOR_ID, PRODUCT_ID);
        nusb::request_device(&[selector])
            .await?
            .ok_or(Error::DeviceNotFound)
    }

    fn with_endpoints(
        endpoint_out: Endpoint<Bulk, Out>,
        endpoint_in: Endpoint<Bulk, In>,
        interface: Interface,
    ) -> Self {
        Em100 {
            _interface: interface,
            endpoint_out,
            endpoint_in,
            mcu: 0,
            fpga: 0,
            serial_no: 0,
            hw_version: HwVersion::Unknown,
            hw_version_raw: 0,
            spi_flash_id: 0,
        }
    }

    /// Open an EM100 device from a DeviceInfo
    pub async fn open_device(device_info: nusb::DeviceInfo) -> Result<Self> {
        let device = device_info.open().await?;
        let interface = device.claim_interface(0).await?;
        let endpoint_out = interface.endpoint::<Bulk, Out>(ENDPOINT_OUT)?;
        let endpoint_in = interface.endpoint::<Bulk, In>(ENDPOINT_IN)?;

        let mut em100 = Self::with_endpoints(endpoint_out, endpoint_in, interface);
        em100.init().await?;
        Ok(em100)
    }

    /// Open an EM100 device.
    ///
    /// If bus and device are specified, opens the device at that location.
    /// If serial_number is specified, opens the device with that serial number.
    /// Otherwise, opens the first EM100 device found.
    pub async fn open(
        bus: Option<u8>,
        device: Option<u8>,
        serial_number: Option<u32>,
    ) -> Result<Self> {
        // USB bus topology is not visible through WebUSB.
        #[cfg(not(target_arch = "wasm32"))]
        if let (Some(bus), Some(dev)) = (bus, device) {
            return Self::open_by_bus_device(bus, dev).await;
        }
        // Bus topology is not visible through WebUSB; reject explicit
        // addressing instead of silently opening the prompted device.
        #[cfg(target_arch = "wasm32")]
        if bus.is_some() || device.is_some() {
            return Err(Error::InvalidArgument(
                "Opening by USB bus/device is not supported in the browser; \
                 use the permission prompt or a serial number instead"
                    .to_string(),
            ));
        }
        if let Some(serial) = serial_number {
            Self::open_by_serial(serial).await
        } else {
            Self::open_first().await
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn open_by_bus_device(bus: u8, dev: u8) -> Result<Self> {
        for device in nusb::list_devices().await? {
            if device.busnum() == bus && device.device_address() == dev {
                if device.vendor_id() == VENDOR_ID && device.product_id() == PRODUCT_ID {
                    return Self::open_device(device).await;
                }
                return Err(Error::InvalidArgument(format!(
                    "USB device on bus {:03}:{:02} is not an EM100pro",
                    bus, dev
                )));
            }
        }
        Err(Error::DeviceNotFound)
    }

    async fn open_by_serial(serial: u32) -> Result<Self> {
        for device in nusb::list_devices().await? {
            if device.vendor_id() == VENDOR_ID && device.product_id() == PRODUCT_ID {
                if let Ok(em100) = Self::open_device(device).await {
                    if em100.serial_no == serial {
                        return Ok(em100);
                    }
                }
            }
        }
        Err(Error::DeviceNotFound)
    }

    /// Open the first available EM100 device
    pub async fn open_first() -> Result<Self> {
        for device in nusb::list_devices().await? {
            if device.vendor_id() == VENDOR_ID && device.product_id() == PRODUCT_ID {
                return Self::open_device(device).await;
            }
        }
        Err(Error::DeviceNotFound)
    }

    /// Initialize the device
    async fn init(&mut self) -> Result<()> {
        // Check device status
        if !self.check_status().await? {
            return Err(Error::StatusUnknown);
        }

        // Get version information
        self.get_version().await?;

        // Get device info (serial number, hardware version)
        self.get_device_info().await?;

        Ok(())
    }

    /// Check device status by reading SPI flash ID
    async fn check_status(&mut self) -> Result<bool> {
        let id = crate::spi::get_spi_flash_id(self).await?;
        self.spi_flash_id = id;
        // Check for Micron M25P16 (EM100Pro, -G2) or MX77L12850F (-G3)
        Ok(id == SPI_FLASH_M25P16 || id == SPI_FLASH_MX77L12850F)
    }

    /// Get firmware version information
    async fn get_version(&mut self) -> Result<()> {
        let (mcu, fpga) = crate::system::get_version(self).await?;
        self.mcu = mcu;
        self.fpga = fpga;
        Ok(())
    }

    /// Get device serial number and hardware version
    async fn get_device_info(&mut self) -> Result<()> {
        let mut data = [0u8; 256];
        crate::spi::read_spi_flash_page(self, 0x1fff00, &mut data).await?;

        self.serial_no = (data[5] as u32) << 24
            | (data[4] as u32) << 16
            | (data[3] as u32) << 8
            | data[2] as u32;
        self.hw_version_raw = data[1];
        self.hw_version = HwVersion::detect(self.spi_flash_id, data[1]);
        Ok(())
    }

    /// Pulse the reset line of the target system for `ms` milliseconds.
    ///
    /// Bit 0 of FPGA register 0x10 is the reset line: clearing it asserts
    /// reset and setting it releases it again. The pulse width is timed by
    /// the host, as the Windows software does.
    pub async fn reset_target(&mut self, ms: u32) -> Result<()> {
        crate::fpga::write_fpga_register(self, Register::RESET_LINE.address(), 0x0e)
            .await
            .map_err(|_| Error::OperationFailed("Couldn't assert reset.".to_string()))?;

        usb::sleep_ms(ms).await;

        crate::fpga::write_fpga_register(self, Register::RESET_LINE.address(), 0x0f)
            .await
            .map_err(|_| Error::OperationFailed("Couldn't release reset.".to_string()))?;

        Ok(())
    }

    /// Check whether `length` bytes of emulated memory are blank (all 0xff).
    ///
    /// The EM100 has no blank-check command of its own, so the whole
    /// emulation buffer is read over USB and checked on the host, as the
    /// Windows software does.
    pub async fn blank_check(&mut self, length: usize) -> Result<()> {
        let data = self.upload(0, length).await.map_err(|_| {
            Error::OperationFailed("Couldn't read the emulated memory.".to_string())
        })?;
        if let Some(offset) = data.iter().position(|&b| b != 0xff) {
            return Err(Error::OperationFailed(format!(
                "Blank check failed: found 0x{:02x} at 0x{:x}",
                data[offset], offset
            )));
        }
        println!("Blank check passed");
        Ok(())
    }

    /// Show a checksum of `length` bytes of emulated memory.
    ///
    /// A plain 32-bit sum of the bytes, matching the Windows software. Like
    /// the blank check, the memory is read over USB and added up on the host.
    pub async fn checksum(&mut self, length: usize) -> Result<()> {
        let data = self.upload(0, length).await.map_err(|_| {
            Error::OperationFailed("Couldn't read the emulated memory.".to_string())
        })?;
        let sum = data.iter().fold(0u32, |acc, &b| acc.wrapping_add(b as u32));
        println!("Checksum: 0x{:08x}", sum);
        Ok(())
    }

    /// Identify the currently emulated flash chip.
    ///
    /// Reads the vendor and device IDs from the FPGA and matches them
    /// against the init sequences in the chip database. Only the first
    /// emulated chip is covered: the second-chip register mapping is
    /// tied to chip selection, which is not ported.
    pub async fn get_chip_type(&mut self, db: &ChipDatabase) -> Result<ChipDesc> {
        let venid = crate::fpga::read_fpga_register(self, Register::CHIP_VENDID.address()).await?;
        let devid = crate::fpga::read_fpga_register(self, Register::CHIP_DEVID.address()).await?;
        db.chips
            .iter()
            .find(|chip| {
                chip.init_register_value(Register::CHIP_DEVID.address()) == Some(devid)
                    && chip.init_register_value(Register::CHIP_VENDID.address()) == Some(venid)
            })
            .cloned()
            .ok_or_else(|| {
                Error::InvalidChip(format!(
                    "Could not identify emulated chip (venid 0x{:04x}, devid 0x{:04x})",
                    venid, devid
                ))
            })
    }

    /// Work out how large the emulated chip is.
    ///
    /// Returns the selected chip's size when one was given, otherwise asks
    /// the EM100 what it is currently emulating, falling back to the
    /// largest size supported (64MB) when that cannot be determined.
    pub async fn emulation_size(
        &mut self,
        selected: Option<&ChipDesc>,
        db: Option<&ChipDatabase>,
    ) -> usize {
        if let Some(chip) = selected {
            return chip.size as usize;
        }
        if let Some(db) = db {
            if let Ok(emulated) = self.get_chip_type(db).await {
                println!("Configured to emulate {}kB chip", emulated.size / 1024);
                return emulated.size as usize;
            }
        }
        0x4000000
    }

    /// Start or stop emulation
    pub async fn set_state(&mut self, run: bool) -> Result<()> {
        crate::fpga::write_fpga_register(
            self,
            Register::EMULATION_STATE.address(),
            if run { 1 } else { 0 },
        )
        .await?;

        // Read the state back: a mismatch can mean a slow FPGA rather than
        // a failure (the C tool never checks), so warn instead of failing
        // and keep exit-status semantics identical to em100. A failed read
        // says nothing about whether the write landed, so ignore it.
        if let Ok(actual_state) = self.get_state().await {
            if actual_state != run {
                eprintln!(
                    "Warning: device still reports {} after {} emulation",
                    if actual_state { "running" } else { "stopped" },
                    if run { "starting" } else { "stopping" }
                );
            }
        }

        Ok(())
    }

    /// Get current emulation state
    pub async fn get_state(&mut self) -> Result<bool> {
        let state =
            crate::fpga::read_fpga_register(self, Register::EMULATION_STATE.address()).await?;
        Ok(state != 0)
    }

    /// Set address mode (3 or 4 byte)
    ///
    /// `enter_4byte` allows the emulated chip to enter 4-byte addressing in
    /// response to a target command (bit 4 of FPGA register 0x4f, sharing
    /// the register with the default address length in bit 0).
    pub async fn set_address_mode(&mut self, mode: u8, enter_4byte: bool) -> Result<()> {
        if mode != 3 && mode != 4 {
            return Err(Error::InvalidArgument(format!(
                "Invalid address mode: {}",
                mode
            )));
        }
        let value = (if mode == 4 { 1 } else { 0 }) | (u16::from(enter_4byte) << 4);
        crate::fpga::write_fpga_register(self, Register::ADDRESS_MODE.address(), value).await?;
        Ok(())
    }

    /// Clear the FPGA SPI trace buffer.
    pub async fn reset_spi_trace(&mut self) -> Result<()> {
        crate::trace::reset_spi_trace(self).await
    }

    /// Fetch one complete set of SPI trace report buffers.
    pub async fn read_spi_trace_reports(&mut self) -> Result<Vec<Vec<u8>>> {
        crate::trace::read_report_buffer(self).await
    }

    /// Get current hold pin state
    pub async fn get_hold_pin_state(&mut self) -> Result<HoldPinState> {
        let val = crate::fpga::read_fpga_register(self, Register::HOLD_PIN.address()).await?;
        match val {
            0 => Ok(HoldPinState::Low),
            2 => Ok(HoldPinState::Float),
            3 => Ok(HoldPinState::Input),
            _ => Err(Error::InvalidResponse),
        }
    }

    /// Set hold pin state
    pub async fn set_hold_pin_state(&mut self, state: HoldPinState) -> Result<()> {
        // Read and acknowledge current state
        let val = crate::fpga::read_fpga_register(self, Register::HOLD_PIN.address()).await?;
        crate::fpga::write_fpga_register(self, Register::HOLD_PIN.address(), (1 << 2) | val)
            .await?;

        // Read again
        let _ = crate::fpga::read_fpga_register(self, Register::HOLD_PIN.address()).await?;

        // Set desired state
        crate::fpga::write_fpga_register(self, Register::HOLD_PIN.address(), state as u16).await?;

        // Verify
        let new_val = crate::fpga::read_fpga_register(self, Register::HOLD_PIN.address()).await?;
        if new_val != state as u16 {
            return Err(Error::OperationFailed(format!(
                "Failed to set hold pin state. Expected {:?}, got {}",
                state, new_val
            )));
        }

        Ok(())
    }

    /// Set chip type for emulation
    pub async fn set_chip_type(&mut self, chip: &ChipDesc) -> Result<()> {
        // Like em100, this does not stop emulation itself: both frontends
        // stop first through DeviceSession::stop_and_configure_chip.
        let fpga_voltage = if self.fpga & 0x8000 != 0 { 1800 } else { 3300 };

        // Check if we need to switch FPGA voltage
        for entry in chip.init.iter().take(chip.init_len) {
            if entry[0] != 0x11 || entry[1] != 0x04 {
                continue;
            }

            let chip_voltage = ((entry[2] as u16) << 8) | (entry[3] as u16);

            let req_voltage = match chip_voltage {
                1601 | 1800 if fpga_voltage == 3300 => Some(18),
                3300 if fpga_voltage == 1800 => Some(33),
                _ => None,
            };

            if let Some(voltage) = req_voltage {
                if !self.set_fpga_voltage(voltage).await? {
                    return Err(Error::OperationFailed(format!(
                        "The current FPGA firmware ({:.1}V) does not support {} {} ({:.1}V)",
                        fpga_voltage as f32 / 1000.0,
                        chip.vendor,
                        chip.name,
                        chip_voltage as f32 / 1000.0
                    )));
                }
            }
            break;
        }

        // Send init sequence
        for entry in chip.init.iter().take(chip.init_len) {
            usb::send_command(&mut self.endpoint_out, chip_command::initialize(entry)).await?;
        }

        // Set FPGA registers
        crate::fpga::write_fpga_register(self, Register::CHIP_CONFIG_C4.address(), 0x01).await?;
        crate::fpga::write_fpga_register(self, Register::CHIP_CONFIG_10.address(), 0x00).await?;
        crate::fpga::write_fpga_register(self, Register::CHIP_CONFIG_81.address(), 0x00).await?;

        // Reset the address width on every chip change, including when moving
        // from a large chip back to a 3-byte-addressed chip. em100 never
        // writes the address register here; rem100 does so deliberately
        // instead of leaving a stale 4-byte mode behind.
        self.set_address_mode(chip.default_address_mode(), false)
            .await?;

        Ok(())
    }

    /// Set FPGA voltage (18 for 1.8V, 33 for 3.3V)
    pub async fn set_fpga_voltage(&mut self, voltage_code: u8) -> Result<bool> {
        // Reconfigure FPGA
        crate::fpga::fpga_reconfigure(self).await?;
        crate::fpga::fpga_set_voltage(self, voltage_code).await?;

        // Must wait 2s before issuing any other USB command
        usb::sleep_ms(2000).await;

        // Verify
        let _ = self.get_version().await;
        let actual = if self.fpga & 0x8000 != 0 { 18 } else { 33 };

        Ok(actual == voltage_code)
    }

    /// Set serial number
    pub async fn set_serial_no(&mut self, serial: u32) -> Result<()> {
        let mut data = [0u8; 256];
        crate::spi::read_spi_flash_page(self, 0x1fff00, &mut data).await?;

        let old_serial = (data[5] as u32) << 24
            | (data[4] as u32) << 16
            | (data[3] as u32) << 8
            | data[2] as u32;

        if old_serial == serial {
            return Ok(());
        }

        data[2..6].copy_from_slice(&serial.to_le_bytes());

        if old_serial != 0xffffffff {
            // The C tool restores only the secret-key and serial pages, but
            // other pages in this sector may contain device-specific data.
            // Read everything before erasing and restore every populated page.
            let mut sector = vec![0u8; 0x10000];
            for (index, page) in sector.chunks_exact_mut(256).enumerate() {
                if index == 255 {
                    page.copy_from_slice(&data);
                } else {
                    crate::spi::read_spi_flash_page(self, 0x1f0000 + (index * 256) as u32, page)
                        .await?;
                }
            }
            crate::spi::unlock_spi_flash(self).await?;
            crate::spi::get_spi_flash_id(self).await?;
            crate::spi::erase_spi_flash_sector(self, 0x1f).await?;
            for (index, page) in sector.chunks_exact(256).enumerate() {
                if page.iter().any(|&byte| byte != 0xff) {
                    crate::spi::write_spi_flash_page(self, 0x1f0000 + (index * 256) as u32, page)
                        .await?;
                }
            }
        } else {
            crate::spi::write_spi_flash_page(self, 0x1fff00, &data).await?;
        }

        // Re-read serial number
        self.get_device_info().await?;

        Ok(())
    }

    /// Download data to SDRAM
    pub async fn download(&mut self, data: &[u8], address: u32) -> Result<()> {
        crate::sdram::write_sdram(self, data, address).await
    }

    /// Upload data from SDRAM
    pub async fn upload(&mut self, address: u32, length: usize) -> Result<Vec<u8>> {
        crate::sdram::read_sdram(self, address, length).await
    }

    /// Get serial number as string
    pub fn serial_string(&self) -> String {
        if self.serial_no == 0xffffffff {
            "N.A.".to_string()
        } else {
            let prefix = if self.hw_version == HwVersion::Em100ProEarly {
                "DP"
            } else {
                "EM"
            };
            format!("{}{:06}", prefix, self.serial_no)
        }
    }

    /// Print device information (CLI convenience)
    #[cfg(feature = "cli")]
    pub fn print_info(&self) {
        let info = self.get_info();
        println!("MCU version: {}", info.mcu_version);
        println!("FPGA version: {}", info.fpga_version);
        println!(
            "Hardware version: {} (0x{:02x})",
            info.hw_version, info.hw_version_raw
        );
        println!("Serial number: {}", info.serial);
    }

    /// Get debug information (voltages and FPGA registers)
    pub async fn get_debug_info(&mut self) -> Result<DebugInfo> {
        system::set_led(self, LedState::BothOff).await?;
        let v1_2 = system::get_voltage(self, GetVoltageChannel::V1_2).await?;
        let e_vcc = system::get_voltage(self, GetVoltageChannel::EVcc).await?;
        system::set_led(self, LedState::BothOn).await?;
        let ref_plus = system::get_voltage(self, GetVoltageChannel::RefPlus).await?;
        let ref_minus = system::get_voltage(self, GetVoltageChannel::RefMinus).await?;
        system::set_led(self, LedState::RedOn).await?;
        let buffer_vcc = system::get_voltage(self, GetVoltageChannel::BufferVcc).await?;
        let trig_vcc = system::get_voltage(self, GetVoltageChannel::TriggerVcc).await?;
        system::set_led(self, LedState::BothOn).await?;
        let rst_vcc = system::get_voltage(self, GetVoltageChannel::ResetVcc).await?;
        let v3_3 = system::get_voltage(self, GetVoltageChannel::V3_3).await?;
        system::set_led(self, LedState::RedOn).await?;
        let buffer_v3_3 = system::get_voltage(self, GetVoltageChannel::BufferV3_3).await?;
        let v5 = system::get_voltage(self, GetVoltageChannel::V5).await?;
        system::set_led(self, LedState::GreenOn).await?;

        let mut fpga_registers = [0u16; 128];
        for (i, register) in fpga_registers.iter_mut().enumerate() {
            *register = crate::fpga::read_fpga_register(self, (i * 2) as u8)
                .await
                .unwrap_or(0xFFFF);
        }

        Ok(DebugInfo {
            voltages: Voltages {
                v1_2,
                e_vcc,
                ref_plus,
                ref_minus,
                buffer_vcc,
                trig_vcc,
                rst_vcc,
                v3_3,
                buffer_v3_3,
                v5,
            },
            fpga_registers,
        })
    }

    /// Debug mode - print voltages and FPGA registers (CLI convenience)
    #[cfg(feature = "cli")]
    pub async fn debug(&mut self) -> Result<()> {
        let info = self.get_debug_info().await?;

        println!("Voltages:");
        println!("  1.2V:        {}mV", info.voltages.v1_2);
        println!("  E_VCC:       {}mV", info.voltages.e_vcc);
        println!("  REF+:        {}mV", info.voltages.ref_plus);
        println!("  REF-:        {}mV", info.voltages.ref_minus);
        println!("  Buffer VCC:  {}mV", info.voltages.buffer_vcc);
        println!("  Trig VCC:    {}mV", info.voltages.trig_vcc);
        println!("  RST VCC:     {}mV", info.voltages.rst_vcc);
        println!("  3.3V:        {}mV", info.voltages.v3_3);
        println!("  Buffer 3.3V: {}mV", info.voltages.buffer_v3_3);
        println!("  5V:          {}mV", info.voltages.v5);

        println!("\nFPGA registers:");
        for (i, register) in info.fpga_registers.iter().enumerate() {
            if i % 8 == 0 {
                print!("\n  {:04x}: ", i * 2);
            }
            print!("{:04x} ", register);
        }
        println!();

        Ok(())
    }

    /// Get device information as structured data
    pub fn get_info(&self) -> DeviceInfo {
        let mcu_version = format!("{}.{:02}", self.mcu >> 8, self.mcu & 0xff);

        let fpga_version = match self.hw_version {
            HwVersion::Em100Pro | HwVersion::Em100ProEarly => {
                if self.fpga > 0x0033 {
                    format!(
                        "{}.{:02} ({})",
                        (self.fpga >> 8) & 0x7f,
                        self.fpga & 0xff,
                        if self.fpga & 0x8000 != 0 {
                            "1.8V"
                        } else {
                            "3.3V"
                        }
                    )
                } else {
                    format!("{}.{:02}", self.fpga >> 8, self.fpga & 0xff)
                }
            }
            HwVersion::Em100ProG2 | HwVersion::Em100ProG3 => {
                format!("{}.{:03}", (self.fpga >> 8) & 0x7f, self.fpga & 0xff)
            }
            _ => format!("{}.{}", self.fpga >> 8, self.fpga & 0xff),
        };

        DeviceInfo {
            mcu_version,
            fpga_version,
            hw_version: self.hw_version,
            hw_version_raw: self.hw_version_raw,
            serial: self.serial_string(),
            fpga_voltage: if self.fpga & 0x8000 != 0 { 1800 } else { 3300 },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{HwVersion, SPI_FLASH_M25P16, SPI_FLASH_MX77L12850F};

    #[test]
    fn g3_is_identified_by_its_spi_flash() {
        // Whatever hardware version byte a G3 stores, it must never be
        // mistaken for an earlier model (and given that model's firmware).
        for byte in [0x00, 0x04, 0x06, 0x07, 0xff] {
            assert_eq!(
                HwVersion::detect(SPI_FLASH_MX77L12850F, byte),
                HwVersion::Em100ProG3
            );
        }
    }

    #[test]
    fn earlier_models_are_identified_by_hw_version_byte() {
        assert_eq!(
            HwVersion::detect(SPI_FLASH_M25P16, 0xff),
            HwVersion::Em100ProEarly
        );
        assert_eq!(
            HwVersion::detect(SPI_FLASH_M25P16, 0x04),
            HwVersion::Em100Pro
        );
        assert_eq!(
            HwVersion::detect(SPI_FLASH_M25P16, 0x06),
            HwVersion::Em100ProG2
        );
        assert_eq!(
            HwVersion::detect(SPI_FLASH_M25P16, 0x07),
            HwVersion::Unknown
        );
    }
}
