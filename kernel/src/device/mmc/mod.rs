//! Host-independent MMC protocol types.
//!
//! This module is the boundary between the MMC/eMMC card state machine and a
//! concrete host controller. Generic card logic only issues [`MmcCommand`]s
//! through [`MmcHost`]; PCI SDHCI and future Qualcomm SDHCI implementations
//! provide the controller-specific transport.

/// Result type used by MMC host-controller operations.
pub type MmcResult<T> = Result<T, MmcError>;

/// Errors returned by an MMC host or card operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmcError {
    /// No card is currently present in the slot.
    NoMedia,
    /// A controller or card operation timed out.
    Timeout,
    /// The controller rejected or failed a command.
    Command,
    /// A data transfer failed.
    Data,
    /// The controller reported an invalid response.
    Response,
    /// The requested operation is not supported.
    Unsupported,
    /// A caller supplied an invalid argument or buffer.
    InvalidArgument,
    /// The requested block range is outside the media.
    OutOfRange,
    /// The card changed while an operation was in progress.
    MediaChanged,
}

impl MmcError {
    /// Return a stable diagnostic string for this error.
    ///
    /// # Returns
    ///
    /// A static human-readable error description.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoMedia => "No MMC media present",
            Self::Timeout => "MMC operation timed out",
            Self::Command => "MMC command failed",
            Self::Data => "MMC data transfer failed",
            Self::Response => "Invalid MMC response",
            Self::Unsupported => "Unsupported MMC operation",
            Self::InvalidArgument => "Invalid MMC argument",
            Self::OutOfRange => "MMC request out of range",
            Self::MediaChanged => "MMC media changed",
        }
    }
}

/// Response encoding expected for an MMC command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmcResponseType {
    /// Command has no response.
    None,
    /// 48-bit response with CRC and command-index validation.
    R1,
    /// R1 response followed by a card-busy interval.
    R1b,
    /// 136-bit CID or CSD response.
    R2,
    /// 48-bit OCR response without CRC or command-index validation.
    R3,
    /// SD assigned relative address, with CRC and command-index validation.
    R6,
    /// SD interface condition, with CRC and command-index validation.
    R7,
}

/// One command submitted to an MMC host controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MmcCommand {
    index: u8,
    argument: u32,
    response: MmcResponseType,
}

impl MmcCommand {
    /// Construct an MMC command.
    ///
    /// # Arguments
    ///
    /// * `index` - Six-bit MMC command index.
    /// * `argument` - Command argument in wire byte order.
    /// * `response` - Expected response encoding.
    ///
    /// # Returns
    ///
    /// A command descriptor suitable for [`MmcHost::send_command`].
    pub const fn new(index: u8, argument: u32, response: MmcResponseType) -> Self {
        Self {
            index,
            argument,
            response,
        }
    }

    /// Get the command index.
    ///
    /// # Returns
    ///
    /// Six-bit MMC command index.
    pub const fn index(self) -> u8 {
        self.index
    }

    /// Get the command argument.
    ///
    /// # Returns
    ///
    /// Raw 32-bit command argument.
    pub const fn argument(self) -> u32 {
        self.argument
    }

    /// Get the expected response type.
    ///
    /// # Returns
    ///
    /// Response encoding selected for this command.
    pub const fn response(self) -> MmcResponseType {
        self.response
    }
}

/// Response words returned by a host controller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MmcResponse {
    words: [u32; 4],
}

impl MmcResponse {
    /// Construct a response in protocol order, independent of the controller.
    ///
    /// # Arguments
    ///
    /// * `words` - Short responses occupy word 0. For R2, word 0 contains
    ///   CID/CSD bits 127:96 and word 3 contains bits 31:0. Controllers which
    ///   strip the CRC byte must restore its position with zero padding.
    ///
    /// # Returns
    ///
    /// A response value.
    pub const fn new(words: [u32; 4]) -> Self {
        Self { words }
    }

    /// Read one response word.
    ///
    /// # Arguments
    ///
    /// * `index` - Protocol word index from 0 through 3.
    ///
    /// # Returns
    ///
    /// The selected word, or zero for an out-of-range index.
    pub const fn word(self, index: usize) -> u32 {
        if index < self.words.len() {
            self.words[index]
        } else {
            0
        }
    }

    /// Return every response word.
    ///
    /// # Returns
    ///
    /// Protocol words ordered from 0 through 3.
    pub const fn words(self) -> [u32; 4] {
        self.words
    }

    /// Extract up to 32 bits from a normalized 128-bit CID/CSD response.
    /// Bit zero is the least significant bit of word 3.
    pub fn bits(self, start: u32, width: u32) -> u32 {
        if width == 0 || width > 32 || start >= 128 || width > 128 - start {
            return 0;
        }
        let index = 3 - (start / 32) as usize;
        let shift = start % 32;
        let mut value = self.words[index] >> shift;
        if shift != 0 && width > 32 - shift {
            value |= self.words[index - 1] << (32 - shift);
        }
        value & (u32::MAX >> (32 - width))
    }
}

/// Optional data phase associated with an MMC command.
pub enum MmcData<'a> {
    /// Read card data into the supplied buffer.
    Read(&'a mut [u8]),
    /// Write the supplied buffer to the card.
    Write(&'a [u8]),
}

impl MmcData<'_> {
    /// Return the transfer length in bytes.
    ///
    /// # Returns
    ///
    /// Length of the read or write buffer.
    pub fn len(&self) -> usize {
        match self {
            Self::Read(buffer) => buffer.len(),
            Self::Write(buffer) => buffer.len(),
        }
    }

    /// Return whether the transfer has no payload.
    ///
    /// # Returns
    ///
    /// `true` when the transfer buffer is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Return whether data flows from the card to memory.
    ///
    /// # Returns
    ///
    /// `true` for a read data phase.
    pub const fn is_read(&self) -> bool {
        matches!(self, Self::Read(_))
    }
}

/// Width of the MMC data bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmcBusWidth {
    /// One data line.
    One,
    /// Four data lines.
    Four,
    /// Eight data lines.
    Eight,
}

/// Card-side signaling timing selected by the bus-width and clock steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmcTiming {
    /// Default speed: up to 25 MHz with legacy sampling.
    Legacy,
    /// SD High Speed: up to 50 MHz at 3.3 V with high-speed sampling.
    HighSpeed,
    /// UHS-I SDR12, 25 MHz at 1.8 V.
    Sdr12,
    /// UHS-I SDR25, 50 MHz at 1.8 V.
    Sdr25,
    /// UHS-I SDR50, 100 MHz at 1.8 V.
    Sdr50,
    /// UHS-I SDR104, up to 208 MHz at 1.8 V with tuned sampling.
    Sdr104,
}

/// Controller interface consumed by host-independent MMC card logic.
pub trait MmcHost: Send {
    /// Maximum sectors in one CMD18/CMD25 request. Hosts advertising more
    /// than one must terminate successful transfers with CMD12 themselves
    /// (for example SDHCI Auto CMD12). Failed transfers may need explicit
    /// CMD12 recovery by the card layer. The default supports single blocks.
    fn max_blocks_per_transfer(&self) -> usize {
        1
    }

    /// Reset and power up the host controller for card identification.
    ///
    /// # Returns
    ///
    /// `Ok(())` when the controller is ready for commands.
    fn reset(&mut self) -> MmcResult<()>;

    /// Program the card bus clock.
    ///
    /// # Arguments
    ///
    /// * `frequency_hz` - Requested clock frequency in hertz.
    ///
    /// # Returns
    ///
    /// `Ok(())` after the clock is stable and enabled.
    fn set_clock(&mut self, frequency_hz: u32) -> MmcResult<()>;

    /// Program the card data-bus width.
    ///
    /// # Arguments
    ///
    /// * `width` - Desired host-side bus width.
    ///
    /// # Returns
    ///
    /// `Ok(())` when the controller accepted the width.
    fn set_bus_width(&mut self, width: MmcBusWidth) -> MmcResult<()>;

    /// Select the host-side sampling timing used for the card bus.
    ///
    /// Controllers without a timing control report
    /// [`MmcError::Unsupported`], allowing the card layer to stay at the
    /// default-speed clock.
    ///
    /// # Arguments
    ///
    /// * `timing` - Card signaling timing to apply.
    ///
    /// # Returns
    ///
    /// `Ok(())` when the controller accepted the timing.
    fn set_timing(&mut self, _timing: MmcTiming) -> MmcResult<()> {
        Err(MmcError::Unsupported)
    }

    /// Supported UHS-I function-group-one bits. A nonzero mask promises a
    /// working 1.8 V switch and a reset that power-cycles the card to 3.3 V.
    fn sd_uhs_modes(&self) -> u8 {
        0
    }

    /// Complete CMD11's DAT-low, clock-stop, 1.8 V rail/pad transition,
    /// clock restart and DAT-high checks. Called only after CMD11 succeeds.
    fn switch_signal_voltage_1v8(&mut self) -> MmcResult<()> {
        Err(MmcError::Unsupported)
    }

    /// Move the host to 1.8 V signalling for a card that is already there
    /// and so must not get CMD11: firmware switched it, and a reset that
    /// cannot cut its power left it at 1.8 V, so it answered ACMD41 without
    /// S18A. Called only when the card's CMD6 status reports UHS-I modes,
    /// which a card does only at 1.8 V.
    fn set_signal_voltage_1v8(&mut self) -> MmcResult<()> {
        Err(MmcError::Unsupported)
    }

    /// Tune and validate the SD CMD19 reference pattern at the current clock.
    fn execute_sd_tuning(&mut self) -> MmcResult<()> {
        Err(MmcError::Unsupported)
    }

    /// Report whether media is currently present.
    ///
    /// # Returns
    ///
    /// `true` when commands may be sent to a card.
    fn card_present(&self) -> bool;

    /// Report whether media can be physically removed from this slot.
    ///
    /// # Returns
    ///
    /// `true` for a removable card slot and `false` for soldered eMMC.
    fn is_removable(&self) -> bool;

    /// Submit one MMC command and its optional data phase.
    ///
    /// # Arguments
    ///
    /// * `command` - Command index, argument, and response type.
    /// * `data` - Optional read or write data phase.
    ///
    /// # Returns
    ///
    /// The decoded host response, or an MMC transport error.
    fn send_command(
        &mut self,
        command: MmcCommand,
        data: Option<MmcData<'_>>,
    ) -> MmcResult<MmcResponse>;
}
