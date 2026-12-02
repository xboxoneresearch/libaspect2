//! Arasan eMMC Controller over SPI
//!
//! Full MMC initialization and data transfer using the SpiBackend transport.
//! Register indices correspond directly to SpiBackend register addresses.

use super::backend::{BusWrite, SpiBackend};
use super::protocol::constants::{
    EraseType, Register, MmcInfo, MmcPresentState,
    commands::*, status::*, *,
};
use crate::error::Error;
use crate::prelude::*;

// ---------------------------------------------------------------------------
// SMC fuse hashes (Xbox debug probe)
// ---------------------------------------------------------------------------

const B1SMCBL_HASH_DEVKIT: [u8; 16] = hex_literal::hex!("C0DE15B90000FFFFA5A55A5A1234FEDC");
const B1SMCBL_HASH_RTL_A: [u8; 16] = hex_literal::hex!("2C0278DBD3716D1996C5E5A4560B3F6A");
const B1SMCBL_HASH_RTL_B: [u8; 16] = hex_literal::hex!("40427E9153E88CA7B2BD3812FEB69B65");
const B1SMCBL_HASH_RTL_C: [u8; 16] = hex_literal::hex!("A3192969B3B3068F1246B9B4EF18E99E");
const B1SMCBL_HASH_RTL_D: [u8; 16] = hex_literal::hex!("DF219ABE760F9B32BCBE86C254010F52");

#[derive(Debug)]
#[allow(non_snake_case, dead_code)]
pub struct SmcFuses {
    ECID: [u8; 8],
    Exp1SMCBLDigest: [u8; 16],
    RsvdPublic: [u8; 8],
    RsvdPrivate: [u8; 8],
    ChipID: [u8; 12],
    SbRev: [u8; 4],
}

impl SmcFuses {
    pub fn from_bytes(data: &[u8; 0x38]) -> Self {
        let mut offset = 0;
        let ecid: [u8; 8] = data[offset..offset + 8].try_into().unwrap();
        offset += 8;
        let exp1smcbldigest: [u8; 16] = data[offset..offset + 16].try_into().unwrap();
        offset += 16;
        let rsvdpublic: [u8; 8] = data[offset..offset + 8].try_into().unwrap();
        offset += 8;
        let rsvdprivate: [u8; 8] = data[offset..offset + 8].try_into().unwrap();
        offset += 8;
        let chipid: [u8; 12] = data[offset..offset + 12].try_into().unwrap();
        offset += 12;
        let sbrev: [u8; 4] = data[offset..offset + 4].try_into().unwrap();

        Self {
            ECID: ecid,
            Exp1SMCBLDigest: exp1smcbldigest,
            RsvdPublic: rsvdpublic,
            RsvdPrivate: rsvdprivate,
            ChipID: chipid,
            SbRev: sbrev,
        }
    }
}

#[cfg(feature = "std")]
impl std::fmt::Display for SmcFuses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        static FLAVORS: &[(&str, [u8; 16])] = &[
            ("Development Mode, SMCFWKey:Devkit", B1SMCBL_HASH_DEVKIT),
            ("Production Mode, SMCFWKey:rtlA", B1SMCBL_HASH_RTL_A),
            ("Production Mode, SMCFWKey:rtlB", B1SMCBL_HASH_RTL_B),
            ("Production Mode, SMCFWKey:rtlC", B1SMCBL_HASH_RTL_C),
            ("Production Mode, SMCFWKey:rtlD", B1SMCBL_HASH_RTL_D),
        ];
        let smc_flavor = match FLAVORS.iter().find(|(_, h)| *h == self.Exp1SMCBLDigest) {
            Some((name, _)) => name.to_string(),
            None => format!("!UNKNOWN! ({})", hex::encode(self.Exp1SMCBLDigest)),
        };
        writeln!(f, "ECID: {}", hex::encode(self.ECID))?;
        writeln!(f, "Exp1SMCBLDigest: {smc_flavor}")?;
        writeln!(f, "RsvdPublic: {}", hex::encode(self.RsvdPublic))?;
        writeln!(f, "RsvdPrivate: {}", hex::encode(self.RsvdPrivate))?;
        writeln!(f, "ChipID: {}", hex::encode(self.ChipID))?;
        writeln!(f, "SB Rev: {}", hex::encode(self.SbRev))
    }
}

/// EmmcReader — the controller
pub struct EmmcFlash<B: SpiBackend, C: ClockTrait + DelayNs + Clone> {
    pub backend: B,
    internal_clock: C,
    initialized: bool,
    block_size: u32,
    clock_mhz: f64,
    cid: [u32; 4],
    csd: [u32; 4],
}

impl<B: SpiBackend, C: ClockTrait + DelayNs + Clone> EmmcFlash<B, C> {
    /// Create a new reader with the specified backend
    pub fn new(backend: B, clock_impl: C) -> Self {
        Self {
            backend,
            internal_clock: clock_impl,
            initialized: false,
            block_size: 0,
            clock_mhz: 0.0,
            cid: [0; 4],
            csd: [0; 4],
        }
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub fn cid(&self) -> EmmcCid {
        EmmcCid::from_response(self.cid)
    }

    pub fn csd(&self) -> EmmcCsd {
        EmmcCsd::from_response(self.csd)
    }

    // -----------------------------------------------------------------------
    // Register helpers
    // -----------------------------------------------------------------------

    fn read_reg(&mut self, r: Register) -> Result<u32, Error> {
        self.backend.read_register(r)
    }

    fn write_reg(&mut self, r: Register, v: u32) -> Result<(), Error> {
        self.backend.write_register(r, v)
    }

    fn modify_reg(&mut self, r: Register, set: u32, clear: u32) -> Result<(), Error> {
        let v = self.read_reg(r)?;
        self.write_reg(r, (v & !clear) | set)
    }

    // -----------------------------------------------------------------------
    // MMC command interface
    // -----------------------------------------------------------------------

    /// Issue a non-data MMC command and wait for completion.
    fn command(&mut self, cmd_word: u32, argument: u32) -> Result<(), Error> {
        self.write_reg(Register::Argument, argument)?;
        self.write_reg(Register::CommandAndTransferMode, cmd_word)?;

        // Wait for Command Complete (bit 0)
        self.poll_bit(Register::InterruptStatus, CMD_COMPLETE, true, true, None)?;

        // Handle response type (bits [17:16] of packed word)
        match (cmd_word >> 16) & 3 {
            0..=2 => {} // none / R2 / R1
            3 => {
                // R1b — also wait for Transfer Complete (bit 1)
                let _ = self.poll_bit(Register::InterruptStatus, TRANSFER_COMPLETE, true, true, Some(5000));
            }
            _ => return Err(Error::RegisterAccessFailed),
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Status polling
    // -----------------------------------------------------------------------

    /// Poll until `(reg_value & mask) == expected`. Returns error on timeout
    /// or if the error-interrupt bit is set (when polling INT_STATUS).
    fn poll_mask(
        &mut self,
        register: Register,
        mask: u32,
        expected: u32,
        clear: bool,
        timeout: Option<u32>,
    ) -> Result<(), Error> {
        let first = self.read_reg(register)?;
        self.poll_mask_from(first, register, mask, expected, clear, timeout)
    }

    /// [`Self::poll_mask`] starting from an already read `val`.
    fn poll_mask_from(
        &mut self,
        mut val: u32,
        register: Register,
        mask: u32,
        expected: u32,
        clear: bool,
        timeout: Option<u32>,
    ) -> Result<(), Error> {
        let clock_clone = self.internal_clock.clone();
        let mut t = Timer::new(&clock_clone);
        let maybe_timer = timeout.map(|val| {
            t.start(Duration::from_millis(val.into()));
            t
        });

        loop {
            if register == Register::InterruptStatus && val & ERROR_INTERRUPT != 0 {
                // Clear the error so we don't loop on it
                let _ = self.write_reg(Register::InterruptStatus, val);
                return Err(Error::MmcHardwareError { status: val });
            }
            if val & mask == expected & mask {
                if clear {
                    self.write_reg(register, mask)?;
                }
                return Ok(());
            }
            if let Some(timer) = &maybe_timer
                && timer.is_expired().unwrap()
            {
                return Err(Error::Timeout);
            }
            val = self.read_reg(register)?;
        }
    }

    /// Perform `writes`, then poll INT_STATUS until every bit in `mask` is
    /// set, without clearing. The writes share a USB transfer with the first
    /// status read.
    fn write_then_poll(&mut self, writes: &[BusWrite], mask: u32, timeout: u32) -> Result<(), Error> {
        let first = self.backend.write_then_read_register(writes, Register::InterruptStatus)?;
        self.poll_mask_from(first, Register::InterruptStatus, mask, mask, false, Some(timeout))
    }

    /// A failed multi-block transfer can leave Command Complete set, which a
    /// following `command()` would take as its own completion.
    fn clear_after_failure(&mut self, result: Result<(), Error>) -> Result<(), Error> {
        if result.is_err() {
            let _ = self.clear_interrupts();
        }
        result
    }

    /// Writes that start a multi-block data command at `lba`.
    fn data_command(&self, cmd: u32, lba: u32, count: u16) -> [BusWrite<'static>; 4] {
        [
            BusWrite::Register(
                Register::BlockSizeCount.into(),
                ((count as u32) << 16) | (self.block_size & 0xFFF),
            ),
            BusWrite::Register(Register::InterruptStatus.into(), CLEAR_INTERRUPTS),
            BusWrite::Register(Register::Argument.into(), lba),
            BusWrite::Register(Register::CommandAndTransferMode.into(), cmd),
        ]
    }

    fn poll_bit(
        &mut self,
        register: Register,
        bit: u8,
        set: bool,
        clear: bool,
        timeout: Option<u32>,
    ) -> Result<(), Error> {
        let mask = 1u32 << bit;
        self.poll_mask(register, mask, if set { mask } else { 0 }, clear, timeout)
    }

    fn clear_interrupts(&mut self) -> Result<(), Error> {
        self.write_reg(Register::InterruptStatus, CLEAR_INTERRUPTS)
    }

    // -----------------------------------------------------------------------
    // Clock control
    // -----------------------------------------------------------------------

    /// Program the clock divider for a target frequency.
    fn set_clock(&mut self, freq_mhz: f64) -> Result<(), Error> {
        // Enable internal clock (bit 0)
        self.modify_reg(Register::ClockControl, 1, 0)?;

        // Wait for Internal Clock Stable (bit 1)
        self.poll_bit(Register::ClockControl, 1, true, false, Some(1000))?;

        // Disable SD Clock Output (bit 2) while reprogramming
        self.modify_reg(Register::ClockControl, 0, 4)?;

        // 10-bit divider: freq = base / (2 * divider)
        let divider = (BASE_CLOCK_MHZ / (2.0 * freq_mhz) + 0.5) as u16;
        let clk = self.read_reg(Register::ClockControl)?;
        let low = (divider << 8) | (clk as u16 & 0x3F) | ((divider >> 2) & 0xC0);
        self.write_reg(Register::ClockControl, (clk & 0xFFFF_0000) | low as u32)?;

        // Re-enable SD Clock Output (bit 2)
        self.modify_reg(Register::ClockControl, 4, 0)?;
        self.clock_mhz = freq_mhz;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Interrupt enables
    // -----------------------------------------------------------------------

    fn enable_interrupts(&mut self) -> Result<(), Error> {
        // INT_STATUS_EN: enable Command Complete, Transfer Complete,
        // Buffer Write/Read Ready, and all error interrupts
        self.write_reg(Register::InterruptStatusEn, INTERRUPT_STATUS_EN)?;
        self.write_reg(Register::InterruptSignalEn, INTERRUPT_SIGNAL_EN)?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Card lifecycle
    // -----------------------------------------------------------------------

    /// CMD0 → CMD1 loop → CMD2 → CMD3: bring card from Idle to Standby.
    fn enter_standby(&mut self) -> Result<(), Error> {
        self.command(CMD0_GO_IDLE, 0)?;

        // Set data timeout counter (bits [19:17])
        self.modify_reg(Register::ClockControl, 0x000E_0000, 0)?;

        // CMD1 loop — wait for card ready (bit 31 of OCR)
        loop {
            self.command(CMD1_SEND_OP_COND, 0x4000_0100)?;
            if self.read_reg(Register::Response0And1)? & 0x8000_0000 != 0 {
                break;
            }
        }

        // CMD2 — read CID
        self.command(CMD2_ALL_SEND_CID, 0)?;
        self.cid = [
            self.read_reg(Register::Response0And1)?,
            self.read_reg(Register::Response2And3)?,
            self.read_reg(Register::Response4And5)?,
            self.read_reg(Register::Response6And7)?,
        ];

        // CMD3 — assign RCA
        self.command(CMD3_SET_RCA, RCA_ARG)?;

        // CMD9 - read CSD
        self.command(CMD9_SEND_CSD, RCA_ARG)?;
        self.csd = [
            self.read_reg(Register::Response0And1)?,
            self.read_reg(Register::Response2And3)?,
            self.read_reg(Register::Response4And5)?,
            self.read_reg(Register::Response6And7)?,
        ];

        Ok(())
    }

    fn select_card(&mut self, select: bool) -> Result<(), Error> {
        if select {
            self.command(CMD7_SELECT_CARD, RCA_ARG)
        } else {
            self.command(CMD7_DESELECT_CARD, 0)
        }
    }

    fn set_block_size(&mut self, size: u32) -> Result<(), Error> {
        self.command(CMD16_SET_BLOCKLEN, size & 0xFFF)?;
        self.block_size = size;
        Ok(())
    }

    fn set_block_count(&mut self, count: u16) -> Result<(), Error> {
        self.write_reg(
            Register::BlockSizeCount,
            ((count as u32) << 16) | (self.block_size & 0xFFF),
        )
    }

    fn send_status(&mut self) -> Result<(), Error> {
        self.command(CMD13_SEND_STATUS, RCA_ARG)
    }

    fn set_xip_output_delay(&mut self, value: u32) -> Result<(), Error> {
        self.write_reg(Register::XipOutputDelay, value)
    }

    pub fn get_present_state(&mut self) -> Result<MmcPresentState, Error> {
        let reg = self.read_reg(Register::PresentState)?;
        Ok(MmcPresentState(reg))
    }

    // -----------------------------------------------------------------------
    // High-speed / HS200 configuration
    // -----------------------------------------------------------------------

    fn configure_high_speed(&mut self, freq_mhz: f64) -> Result<(), Error> {
        if freq_mhz > 25.0 {
            // 1.8V signalling (bit 19 in Host Control 2)
            self.modify_reg(Register::AutoCmdHost2, 0x0008_0000, 0)?;
            // High-Speed Enable (bit 2 of Host Control)
            self.modify_reg(Register::HostControl, 4, 0)?;
            let xip = if freq_mhz > 52.0 { 0 } else { 0x0007_0001 };
            self.set_xip_output_delay(xip)?;
        }
        self.set_clock(freq_mhz)?;
        if freq_mhz > 52.0 {
            self.tuning()?;
        }
        Ok(())
    }

    /// Full card init: identification → select → switch timing → high-speed clock.
    fn mmc_init(&mut self, freq_mhz: f64) -> Result<(), Error> {
        self.clear_interrupts()?;

        self.enter_standby()?;
        self.select_card(true)?;

        // CMD6 SWITCH: HS_TIMING = 1 initially
        self.command(CMD6_SWITCH, TIMING_HS)?;

        // CMD6 SWITCH: BUS_WIDTH = 8-bit (EXT_CSD[183] = 2)
        // Must tell the card BEFORE switching host controller bus width
        self.command(CMD6_SWITCH, 0x03B7_0200)?;

        // 8-bit bus width on host side: clear bits [5:3], set bit 5
        let hc = (self.read_reg(Register::HostControl)? & !0x38) | 0x20;
        self.write_reg(Register::HostControl, hc)?;

        self.set_block_size(BLOCK_SIZE as u32)?;

        let freq = if freq_mhz > 0.0 {
            freq_mhz
        } else {
            self.clock_mhz
        };
        self.clock_mhz = freq;

        // Select timing mode by target speed
        let timing = if freq > 52.0 {
            TIMING_HS200 // HS200
        } else if freq > 25.0 {
            TIMING_HS // High Speed
        } else {
            TIMING_LEGACY // Legacy
        };
        self.command(CMD6_SWITCH, timing)?;

        self.configure_high_speed(freq)
    }

    // -----------------------------------------------------------------------
    // HS200 tuning
    // -----------------------------------------------------------------------

    fn tuning(&mut self) -> Result<(), Error> {
        let saved_bs = self.block_size;
        self.block_size = 128;

        self.write_reg(Register::VendorTuning, 32)?;
        // Execute Tuning (bit 22 in Host Control 2)
        self.modify_reg(Register::AutoCmdHost2, 0x0040_0000, 0)?;

        loop {
            let mut buf = [0u8; 128];
            self.backend.read_data(Register::DataFifo, &mut buf)?;

            if self.read_reg(Register::AutoCmdHost2)? & 0x0040_0000 == 0 {
                self.block_size = saved_bs;
                return Ok(());
            }
        }
    }
    
    // -----------------------------------------------------------------------
    // Extended CSD
    // -----------------------------------------------------------------------

    pub fn read_ext_csd(&mut self, buf: &mut [u8; EXT_CSD_SIZE]) -> Result<(), Error> {
        self.set_block_count(1)?;
        self.clear_interrupts()?;

        // CMD8 SEND_EXT_CSD (data read)
        self.write_reg(Register::Argument, 0)?;
        self.write_reg(Register::CommandAndTransferMode, CMD8_SEND_EXT_CSD)?;

        // Wait for Command Complete
        self.poll_bit(Register::InterruptStatus, CMD_COMPLETE, true, true, Some(1000))?;

        // Wait for Buffer Read Ready (bit 5)
        self.poll_bit(Register::InterruptStatus, DATA_READ_READY, true, true, Some(1000))?;

        // Read 512 bytes
        buf.fill(0);
        self.backend.read_data(Register::DataFifo, buf)?;

        // Wait for Transfer Complete (bit 1)
        self.poll_bit(Register::InterruptStatus, TRANSFER_COMPLETE, true, true, Some(1000))?;

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Public API: initialization
    // -----------------------------------------------------------------------

    /// Full initialization: bridge setup → sanity check → card init.
    ///
    /// Initializes the card at ~50 MHz (high-speed mode). Use `init_at_freq`
    /// for a different target clock.
    pub fn init(&mut self) -> Result<(), Error> {
        self.init_at_freq(50.0)
    }

    /// Initialize at a specific target clock frequency (MHz).
    ///
    /// * `<= 25.0` — Legacy mode
    /// * `<= 52.0` — High-Speed mode
    /// * `> 52.0`  — HS200 mode (with tuning)
    pub fn init_at_freq(&mut self, freq_mhz: f64) -> Result<(), Error> {
        if self.initialized {
            return Ok(());
        }

        // Hardware init (GPIO, SPI, reset)
        self.backend.initialize()?;

        // Enable the SPI → eMMC bridge
        self.backend
            .write_register(Register::InitCommand, 0x0000_0003)?;

        // Wait for the bridge to come up (retries with backoff)
        self.sanity_check()?;

        // Ramp up SPI bus clock now that the link is verified
        // FT2232H supports up to 30 MHz
        self.backend.set_spi_clock_khz(30_000)?;

        // Enable eMMC interrupts so polling works
        self.enable_interrupts()?;

        // Init flash controller clock
        // Start with a slow identification clock (~400 kHz)
        self.set_clock(0.4)?;

        // Run full MMC init: standby → select → switch → high-speed clock
        self.mmc_init(freq_mhz)?;

        self.initialized = true;
        Ok(())
    }

    /// Reinitialize the controller clock/bus without re-enumerating the card.
    /// Use this after the card is already selected but you want a new speed.
    pub fn controller_init(&mut self, freq_mhz: f64) -> Result<(), Error> {
        let hc = (self.read_reg(Register::HostControl)? & !0x38) | 0x20;
        self.write_reg(Register::HostControl, hc)?;
        self.set_block_size(BLOCK_SIZE as u32)?;

        let freq = if freq_mhz > 0.0 {
            freq_mhz
        } else {
            self.clock_mhz
        };
        self.clock_mhz = freq;
        self.configure_high_speed(freq)
    }

    // -----------------------------------------------------------------------
    // Sanity check
    // -----------------------------------------------------------------------

    fn sanity_check(&mut self) -> Result<(), Error> {
        // The bridge may need time after reset/enable; retry with backoff.
        for attempt in 0..10 {
            if attempt > 0 {
                self.internal_clock.delay_ms(50 * attempt as u32);
            }
            match self.try_sanity_check() {
                Ok(()) => return Ok(()),
                Err(_) if attempt < 9 => continue,
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    fn try_sanity_check(&mut self) -> Result<(), Error> {
        for test_value in [0x1234_5678u32, 0xEDCB_A987, 0x1234_5678, 0xEDCB_A987] {
            self.backend
                .write_register(Register::Argument, test_value)?;
            let readback = self.backend.read_register(Register::Argument)?;
            if readback != test_value {
                return Err(Error::SanityCheckFailed {
                    expected: test_value,
                    actual: readback,
                });
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Public API: read / write pages
    // -----------------------------------------------------------------------

    pub fn get_mmc_info(&mut self) -> Result<MmcInfo, Error> {
        if !self.is_initialized() {
            return Err(Error::InitializationFailed);
        }

        let mut ext_csd = [0u8; EXT_CSD_SIZE];
        self.read_ext_csd(&mut ext_csd)?;
        
        Ok(MmcInfo {
            cid: self.cid(), csd: self.csd(), ext_csd: ExtCsd::from_bytes(ext_csd)
        })
    }
    
    /// Read a single 512-byte block at the given LBA.
    pub fn read_page(&mut self, lba: u32, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), Error> {
        self.set_block_count(1)?;
        self.clear_interrupts()?;

        // CMD17 READ_SINGLE_BLOCK
        self.write_reg(Register::Argument, lba)?;
        self.write_reg(Register::CommandAndTransferMode, CMD17_READ_SINGLE_BLOCK)?;

        // Command Complete
        self.poll_bit(Register::InterruptStatus, CMD_COMPLETE, true, true, Some(1000))?;

        // Buffer Read Ready (bit 5)
        self.poll_bit(Register::InterruptStatus, DATA_READ_READY, true, true, Some(1000))?;

        // Read 512 bytes from the data FIFO
        self.backend.read_data(Register::DataFifo, buf)?;

        // Transfer Complete (bit 1)
        self.poll_bit(Register::InterruptStatus, TRANSFER_COMPLETE, true, true, Some(1000))?;

        Ok(())
    }

    /// Read multiple contiguous 512-byte blocks.
    ///
    /// `buf` must be at least `count * 512` bytes.
    pub fn read_pages(&mut self, start_lba: u32, buf: &mut [u8], count: usize) -> Result<(), Error> {
        assert_eq!(buf.len(), count * BLOCK_SIZE);
        if count == 0 {
            return Ok(());
        }
        if count == 1 {
            let page: &mut [u8; BLOCK_SIZE] = (&mut buf[..BLOCK_SIZE]).try_into().unwrap();
            return self.read_page(start_lba, page);
        }

        let result = self.read_blocks(start_lba, buf, count);
        self.clear_after_failure(result)
    }

    fn read_blocks(&mut self, start_lba: u32, buf: &mut [u8], count: usize) -> Result<(), Error> {
        // CMD18 READ_MULTIPLE_BLOCK, then wait for Command Complete and
        // Buffer Read Ready. Buffer Read Ready is intentionally not cleared.
        let setup = self.data_command(CMD18_READ_MULTIPLE_BLOCK, start_lba, count as u16);
        self.write_then_poll(&setup, (1 << CMD_COMPLETE) | (1 << DATA_READ_READY), 5000)?;

        self.backend.read_data(Register::DataFifo, buf)?;

        // Command Complete is cleared with the Transfer Complete poll.
        let clear = [BusWrite::Register(Register::InterruptStatus.into(), 1 << CMD_COMPLETE)];
        self.write_then_poll(&clear, 1 << TRANSFER_COMPLETE, 5000)?;
        self.write_reg(Register::InterruptStatus, 1 << TRANSFER_COMPLETE)
    }

    /// Write a single 512-byte block at the given LBA.
    pub fn write_page(&mut self, lba: u32, buf: &[u8; BLOCK_SIZE]) -> Result<(), Error> {
        self.set_block_count(1)?;
        self.clear_interrupts()?;

        // CMD24 WRITE_BLOCK
        self.write_reg(Register::Argument, lba)?;
        self.write_reg(Register::CommandAndTransferMode, CMD24_WRITE_BLOCK)?;

        // Command Complete
        self.poll_bit(Register::InterruptStatus, CMD_COMPLETE, true, true, Some(1000))?;

        // Buffer Write Ready (bit 4)
        self.poll_bit(Register::InterruptStatus, DATA_WRITE_READY, true, true, Some(1000))?;

        // Write 512 bytes to the data FIFO
        self.backend.write_data(Register::DataFifo, buf)?;

        // Transfer Complete (bit 1)
        self.poll_bit(Register::InterruptStatus, TRANSFER_COMPLETE, true, true, Some(5000))?;

        Ok(())
    }

    /// Write multiple contiguous 512-byte blocks.
    ///
    /// `buf` must be at least `count * 512` bytes.
    pub fn write_pages(&mut self, start_lba: u32, buf: &[u8], count: usize) -> Result<(), Error> {
        assert_eq!(buf.len(), count * BLOCK_SIZE);
        if count == 0 {
            return Ok(());
        }
        if count == 1 {
            let page: &[u8; BLOCK_SIZE] = buf[..BLOCK_SIZE].try_into().unwrap();
            return self.write_page(start_lba, page);
        }

        let result = self.write_blocks(start_lba, buf, count);
        self.clear_after_failure(result)
    }

    fn write_blocks(&mut self, start_lba: u32, buf: &[u8], count: usize) -> Result<(), Error> {
        // CMD25 WRITE_MULTIPLE_BLOCK, then wait for Command Complete and the
        // first Buffer Write Ready.
        let setup = self.data_command(CMD25_WRITE_MULTIPLE_BLOCK, start_lba, count as u16);
        self.write_then_poll(&setup, (1 << CMD_COMPLETE) | (1 << DATA_WRITE_READY), 5000)?;

        // The controller buffers one block; Buffer Write Ready (bit 4) is set
        // again for each. One transfer clears it, sends the block and reads
        // the status for the next block, or for Transfer Complete after the
        // last. The card may be busy with garbage collection between blocks.
        let status = Register::InterruptStatus.into();
        for (i, block) in buf.chunks(BLOCK_SIZE).enumerate() {
            let next = if i + 1 == count { TRANSFER_COMPLETE } else { DATA_WRITE_READY };
            let writes = [
                BusWrite::Register(status, 1 << CMD_COMPLETE),
                BusWrite::Register(status, 1 << DATA_WRITE_READY),
                BusWrite::Data(Register::DataFifo.into(), block),
            ];
            // Command Complete is cleared with the first block only.
            let writes = if i == 0 { &writes[..] } else { &writes[1..] };
            self.write_then_poll(writes, 1 << next, 5000)?;
        }

        self.write_reg(Register::InterruptStatus, 1 << TRANSFER_COMPLETE)
    }

    // -----------------------------------------------------------------------
    // Erase / Trim / Discard
    // -----------------------------------------------------------------------

    pub fn erase(&mut self, kind: EraseType, start_byte: u64, length: u64) -> Result<(), Error> {
        if start_byte & 0x1FF != 0 || length & 0x1FF != 0 {
            return Err(Error::RegisterAccessFailed);
        }
        if length == 0 {
            return Ok(());
        }

        let start_sec = (start_byte >> 9) as u32;
        let end_sec = start_sec + (length >> 9) as u32;

        self.set_block_size(BLOCK_SIZE as u32)?;

        let mut erase_group: u32 = 1;
        let mut ecsd = [0u8; EXT_CSD_SIZE];
        self.read_ext_csd(&mut ecsd)?;
        
        if kind == EraseType::Erase {
            erase_group = (ecsd[EXT_CSD_HC_ERASE_GRP_SIZE] as u32) << 10;
        } else if kind == EraseType::Trim {
            if ecsd[EXT_CSD_SEC_FEATURE_SUPPORT] & 0x10 == 0 {
                return Err(Error::MmcNotSupported);
            }
        }

        if !start_sec.is_multiple_of(erase_group) || !end_sec.is_multiple_of(erase_group) {
            return Err(Error::RegisterAccessFailed);
        }

        if kind == EraseType::Erase {
            self.command(CMD6_SWITCH, 0x03B1_0000)?; // enhanced-erase attribute
        }

        self.command(CMD35_ERASE_GROUP_START, start_sec)?;

        let last = end_sec
            .checked_sub(erase_group)
            .ok_or(Error::RegisterAccessFailed)?;
        if start_sec > last {
            return Err(Error::RegisterAccessFailed);
        }

        self.command(CMD36_ERASE_GROUP_END, last)?;
        self.command(CMD38_ERASE, kind as u32)?;
        self.send_status()
    }

    // -----------------------------------------------------------------------
    // Sanitize
    // -----------------------------------------------------------------------

    pub fn sanitize(&mut self) -> Result<(), Error> {
        let mut ecsd = [0u8; EXT_CSD_SIZE];
        self.read_ext_csd(&mut ecsd)?;
        if ecsd[EXT_CSD_SEC_FEATURE_SUPPORT] & 0x40 == 0 {
            return Err(Error::MmcNotSupported);
        }
        self.command(CMD6_SWITCH, 0x03A5_FF00)?;
        self.send_status()
    }

    // -----------------------------------------------------------------------
    // Async abort
    // -----------------------------------------------------------------------

    pub fn async_abort(&mut self, is_read: bool) -> Result<(), Error> {
        self.clear_interrupts()?;
        let cmd = if is_read { CMD12_STOP_READ } else { CMD12_STOP_WRITE };
        self.command(cmd, 0)?;
        self.modify_reg(Register::ClockControl, CLK_SW_RESET_CMD_DAT, 0)?;
        self.poll_mask(Register::ClockControl, CLK_SW_RESET_CMD_DAT, 0, false, Some(5000))
    }

    // -----------------------------------------------------------------------
    // Fuse dump (Xbox debug probe specific)
    // -----------------------------------------------------------------------

    pub fn dump_fuses(&mut self) -> Result<SmcFuses, Error> {
        self.backend.initialize()?;
        self.backend
            .write_register(Register::InitCommand, 0x0000_0003)?;

        // Wait for bridge to come up
        self.sanity_check()?;

        let mut buf = [0u8; 0x38];
        let mut pos = 0;
        for reg in Register::XipDataFirst.address()..=Register::XipDataLast.address() {
            let value = self.backend.read_register(reg)?;
            buf[pos..pos + size_of::<u32>()].copy_from_slice(&value.to_le_bytes());
            pos += size_of::<u32>();
        }

        Ok(SmcFuses::from_bytes(&buf))
    }

    // -----------------------------------------------------------------------
    // Debug
    // -----------------------------------------------------------------------

    /// Print all standard flash controller registers.
    #[cfg(feature = "std")]
    pub fn dump_registers(&mut self) {
        for i in 0u8..=0x0F {
            if let Some(reg) = Register::from_address(i) {
                if let Ok(v) = self.read_reg(reg) {
                    println!("reg[0x{i:02X}] = 0x{v:08X}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mock delay
    #[derive(Clone)]
    struct MockClock;

    impl DelayNs for MockClock {
        fn delay_ns(&mut self, _ns: u32) {}
    }

    impl ClockTrait for MockClock {
        type Instant = std::time::Instant;

        fn now(&self) -> Self::Instant {
            std::time::Instant::now()
        }
    }

    struct MockBackend {
        registers: std::collections::HashMap<u8, u32>,
    }

    impl MockBackend {
        fn new() -> Self {
            Self {
                registers: std::collections::HashMap::new(),
            }
        }
    }

    impl SpiBackend for MockBackend {
        fn write_register<T: Into<u8>>(&mut self, register: T, data: u32) -> Result<(), Error> {
            self.registers.insert(register.into(), data);
            Ok(())
        }

        fn read_register<T: Into<u8>>(&mut self, register: T) -> Result<u32, Error> {
            Ok(*self.registers.get(&register.into()).unwrap_or(&0))
        }

        fn read_data<T: Into<u8>>(&mut self, _register: T, buffer: &mut [u8]) -> Result<(), Error> {
            buffer.fill(0);
            Ok(())
        }

        fn reset(&mut self) -> Result<(), Error> {
            Ok(())
        }

        fn initialize(&mut self) -> Result<(), Error> {
            Ok(())
        }

        fn set_spi_clock_khz(&mut self, _freq_khz: u32) -> Result<(), Error> {
            Ok(())
        }
    }

    #[test]
    fn test_read_write_register() {
        let backend = MockBackend::new();
        let mut reader = EmmcFlash::new(backend, MockClock);

        reader.write_reg(Register::Argument, 0xDEAD_BEEF).unwrap();
        let value = reader.read_reg(Register::Argument).unwrap();
        assert_eq!(value, 0xDEAD_BEEF);
    }

    #[derive(Debug, PartialEq)]
    enum BusOp {
        Write { register: u8, data: u32 },
        Read { register: u8 },
        Data { register: u8, len: usize },
        ReadData { register: u8, len: usize },
    }

    /// Reports every interrupt-status bit except errors (or every bit when
    /// `fail` is set), logs bus operations and counts USB transfers: a round
    /// trip per read, a send per write outside `write_then_read_register`.
    #[derive(Default)]
    struct RecordingBackend {
        log: Vec<BusOp>,
        round_trips: usize,
        sends: usize,
        batching: bool,
        fail: bool,
    }

    impl RecordingBackend {
        fn transfer(&mut self, round_trip: bool) {
            if self.batching {
                return;
            }
            if round_trip { self.round_trips += 1 } else { self.sends += 1 }
        }
    }

    impl SpiBackend for RecordingBackend {
        fn write_register<T: Into<u8>>(&mut self, register: T, data: u32) -> Result<(), Error> {
            self.log.push(BusOp::Write { register: register.into(), data });
            self.transfer(false);
            Ok(())
        }

        fn read_register<T: Into<u8>>(&mut self, register: T) -> Result<u32, Error> {
            let register = register.into();
            self.log.push(BusOp::Read { register });
            self.transfer(true);
            let status = if self.fail { 0xffff } else { 0x7fff };
            Ok(if register == Register::InterruptStatus.into() { status } else { 0 })
        }

        fn read_data<T: Into<u8>>(&mut self, register: T, buffer: &mut [u8]) -> Result<(), Error> {
            self.log.push(BusOp::ReadData { register: register.into(), len: buffer.len() });
            self.transfer(true);
            buffer.fill(0);
            Ok(())
        }

        fn write_data<T: Into<u8> + Copy>(&mut self, register: T, buffer: &[u8]) -> Result<(), Error> {
            self.log.push(BusOp::Data { register: register.into(), len: buffer.len() });
            self.transfer(false);
            Ok(())
        }

        fn write_then_read_register<T: Into<u8>>(
            &mut self,
            writes: &[BusWrite],
            register: T,
        ) -> Result<u32, Error> {
            self.batching = true;
            for write in writes {
                match *write {
                    BusWrite::Register(r, v) => self.write_register(r, v)?,
                    BusWrite::Data(r, d) => self.write_data(r, d)?,
                }
            }
            let value = self.read_register(register);
            self.batching = false;
            self.round_trips += 1;
            value
        }

        fn reset(&mut self) -> Result<(), Error> {
            Ok(())
        }

        fn initialize(&mut self) -> Result<(), Error> {
            Ok(())
        }

        fn set_spi_clock_khz(&mut self, _freq_khz: u32) -> Result<(), Error> {
            Ok(())
        }
    }

    #[test]
    fn test_write_pages_waits_for_buffer_before_each_block() {
        let mut flash = EmmcFlash::new(RecordingBackend::default(), MockClock);

        flash.write_pages(0, &[0u8; 3 * BLOCK_SIZE], 3).unwrap();

        let log = &flash.backend.log;
        let ready_clear = BusOp::Write {
            register: Register::InterruptStatus.into(),
            data: 1 << DATA_WRITE_READY,
        };
        let block = BusOp::Data { register: Register::DataFifo.into(), len: BLOCK_SIZE };
        let data: Vec<usize> = log.iter().enumerate()
            .filter(|(_, op)| matches!(op, BusOp::Data { .. })).map(|(i, _)| i).collect();
        assert_eq!(data.len(), 3);
        for &i in &data {
            assert_eq!(log[i], block);
            assert_eq!(log[i - 1], ready_clear);
        }
    }

    #[test]
    fn test_write_pages_costs_one_round_trip_per_block() {
        let mut flash = EmmcFlash::new(RecordingBackend::default(), MockClock);
        flash.write_pages(0, &[0u8; 3 * BLOCK_SIZE], 3).unwrap();
        // Command setup with the first status read, then one per block;
        // only the final Transfer Complete clear goes out alone.
        assert_eq!((flash.backend.round_trips, flash.backend.sends), (4, 1));
        assert_eq!(
            flash.backend.log.last(),
            Some(&BusOp::Write {
                register: Register::InterruptStatus.into(),
                data: 1 << TRANSFER_COMPLETE,
            })
        );
    }

    #[test]
    fn test_read_pages_batches_command_setup() {
        let mut flash = EmmcFlash::new(RecordingBackend::default(), MockClock);
        flash.read_pages(7, &mut [0u8; 2 * BLOCK_SIZE], 2).unwrap();
        let status = Register::InterruptStatus.into();
        let write = |register: Register, data| BusOp::Write { register: register.into(), data };
        assert_eq!(
            flash.backend.log,
            [
                write(Register::BlockSizeCount, 2 << 16),
                write(Register::InterruptStatus, CLEAR_INTERRUPTS),
                write(Register::Argument, 7),
                write(Register::CommandAndTransferMode, CMD18_READ_MULTIPLE_BLOCK),
                BusOp::Read { register: status },
                BusOp::ReadData { register: Register::DataFifo.into(), len: 2 * BLOCK_SIZE },
                write(Register::InterruptStatus, 1 << CMD_COMPLETE),
                BusOp::Read { register: status },
                write(Register::InterruptStatus, 1 << TRANSFER_COMPLETE),
            ]
        );
        assert_eq!((flash.backend.round_trips, flash.backend.sends), (3, 1));
    }

    #[test]
    fn test_failed_multi_block_transfer_clears_interrupts() {
        let clear_all = BusOp::Write {
            register: Register::InterruptStatus.into(),
            data: CLEAR_INTERRUPTS,
        };
        let failing = || {
            EmmcFlash::new(RecordingBackend { fail: true, ..Default::default() }, MockClock)
        };

        let mut flash = failing();
        let result = flash.write_pages(0, &[0u8; 2 * BLOCK_SIZE], 2);
        assert!(matches!(result, Err(Error::MmcHardwareError { .. })));
        assert_eq!(flash.backend.log.last(), Some(&clear_all));

        let mut flash = failing();
        let result = flash.read_pages(0, &mut [0u8; 2 * BLOCK_SIZE], 2);
        assert!(matches!(result, Err(Error::MmcHardwareError { .. })));
        assert_eq!(flash.backend.log.last(), Some(&clear_all));
    }

    #[test]
    fn test_sanity_check() {
        let backend = MockBackend::new();
        let mut reader = EmmcFlash::new(backend, MockClock);
        reader.sanity_check().unwrap();
    }
}
