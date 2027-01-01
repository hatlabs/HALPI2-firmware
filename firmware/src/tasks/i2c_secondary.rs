use super::flash_writer::FLASH_WRITER_STATUS;
use crate::config::{
    FLASH_WRITE_BLOCK_SIZE, FW_VERSION, I2C_ADDR, IIN_MAX_VALUE, MAX_TEMPERATURE_VALUE,
    MIN_TEMPERATURE_VALUE, VIN_MAX_VALUE, VSCAP_MAX_VALUE,
};
use crate::config_resources::I2CSecondaryResources;
use crate::tasks::config_manager::{
    get_auto_restart, get_iin_correction_scale, get_solo_depleting_timeout_ms,
    get_vin_correction_scale, get_vscap_correction_scale, get_vscap_power_off_threshold,
    get_vscap_power_on_threshold, set_auto_restart, set_iin_correction_scale,
    set_solo_depleting_timeout_ms, set_vin_correction_scale, set_vscap_correction_scale,
    set_vscap_power_off_threshold, set_vscap_power_on_threshold, get_usb_port_state, set_usb_port_state,
    get_hardware_version, set_hardware_version,
};
use crate::tasks::flash_writer::{
    FLASH_WRITE_REQUEST_CHANNEL, FlashUpdateState, FlashWriteCommand,
};
use crate::tasks::gpio_input::INPUTS;
use crate::tasks::led_blinker::{
    LED_BLINKER_EVENT_CHANNEL, LEDBlinkerEvents, LedOverrideCommand, NUM_LEDS as LED_NUM_LEDS,
    get_led_brightness, set_led_brightness,
};
use crate::tasks::state_machine::{
    STATE_MACHINE_EVENT_CHANNEL, StateMachineEvents, get_state_machine_state, state_as_u8,
};
use crc::{CRC_32_ISO_HDLC, Crc};
use defmt::{debug, error, info};
use embassy_executor::task;
use embassy_rp::peripherals::I2C1;
use embassy_rp::{bind_interrupts, i2c, i2c_slave};

// Following commands are supported by the I2C secondary interface:
//
// - Read  0x01: Query legacy hardware version (1 byte)
// - Read  0x02: Query legacy firmware version (1 byte)
// - Read  0x03: Query hardware version (4 bytes)
// - Read  0x04: Query firmware version (4 bytes)
// - Read  0x10: Query Raspi power state (1 byte, 0=off, 1=on)
// - Write 0x10 0x00: Set Raspi power off
// - Read  0x12: Query watchdog timeout (2 bytes, ms)
// - Write 0x12 [NN NN]: Set watchdog timeout to NNNN ms (u16, big-endian)
// - Write 0x12 0x00 0x00: Disable watchdog
// - Read  0x13: Query power-on supercap threshold voltage (2 bytes, scaled to 00..VSCAP_MAX_VALUE)
// - Write 0x13 [NN NN]: Set power-on supercap threshold voltage to NNNN/0xFFFF*VSCAP_MAX_VALUE V (u16, big-endian)
// - Read  0x14: Query power-off supercap threshold voltage (2 bytes, scaled to 00..VSCAP_MAX_VALUE))
// - Write 0x14 [NN NN]: Set power-off supercap threshold voltage to NNNN/0xFFFF*VSCAP_MAX_VALUE V (u16, big-endian)
// - Read  0x15: Query state machine state (1 byte, placeholder)
// - Read  0x16: Query watchdog elapsed (always returns 0x00)
// - Read  0x17: Query LED brightness setting (1 byte)
// - Write 0x17 [NN]: Set LED brightness to NN
// - Read  0x18: Query auto restart setting (1 byte, 0=disabled, 1=enabled)
// - Write 0x18 [NN]: Set auto restart to NN (0=disabled, 1=enabled)
// - Read  0x19: Query solo depleting timeout (4 bytes, milliseconds, big-endian)
// - Write 0x19 [NN NN NN NN]: Set solo depleting timeout to NNNNNNNN ms (u32, big-endian)
// - Read  0x1a: Query USB port enable state (1 byte, bitfield: bit 0=USB0, bit 1=USB1, bit 2=USB2, bit 3=USB3)
// - Write 0x1a [NN]: Set USB port enable state (bitfield: 0=disabled, 1=enabled)
// - Read  0x20: Query DC IN voltage (2 bytes, scaled u16)
// - Read  0x21: Query supercap voltage (2 bytes, scaled u16)
// - Read  0x22: Query DC IN current (2 bytes, scaled u16)
// - Read  0x23: Query MCU temperature (2 bytes, scaled u16)
// - Read  0x24: Query PCB temperature (2 bytes, scaled u16)
// - Read  0x25: Query device unique ID (8 bytes)
// - Write 0x60 [NUM_LEDS * 6 bytes]: LED override (R,G,B,Alpha,TransitionMs_BE per LED).
//     Only processed in OperationalCoOp state. Alpha=0 means no override for that LED.
//     Overrides auto-clear after 5 seconds without updates.
// - Write 0x30: [ANY]: Initiate shutdown
// - Write 0x31: [ANY]: Initiate sleep shutdown
// - Read  0x50: Query VIN correction scale (4 bytes, f32)
// - Write 0x50 [NN NN NN NN]: Set VIN correction scale to NNNNNNNN (f32, little-endian)
// - Read  0x51: Query VSCAP correction scale (4 bytes, f32)
// - Write 0x51 [NN NN NN NN]: Set VSCAP correction scale to NNNNNNNN (f32, little-endian)
// - Read  0x52: Query IIN correction scale (4 bytes, f32)
// - Write 0x52 [NN NN NN NN]: Set IIN correction scale to NNNNNNNN (f32, little-endian)

//
// Device Firmware Update (DFU) protocol:
// - Write 0x40 [NN NN NN NN]: Start DFU, firmware size is NNNNNNNN bytes (u32, big-endian)
// - Read  0x41: Read DFU status (1 byte, see DFUState enum)
// - Read  0x42: Read number of blocks written (2 bytes, u16)
// - Write 0x43 [CRC32(4) BLOCKNUM(2) LEN(2) DATA]: Upload a block of DFU data
//      - CRC32: CRC32 of BLOCKNUM+LEN+DATA (ISO HDLC)
//      - BLOCKNUM: Block number (u16, big-endian)
//      - LEN: Length of DATA (u16, big-endian)
//      - DATA: Firmware data
// - Write 0x44: Commit the uploaded DFU data
// - Write 0x45: Abort the DFU process
//
// Notes:
// - Every DFU write command must be followed by a Read DFU Status command (0x41) to get the current status.
// - An update always starts with a StartDFU command (0x40), followed by a sequence of UploadBlock commands (0x43).
//   The block size is 4096, and the last block may be smaller. If the status query indicates that the write queue is full,
//   the sender should wait before retrying. After all blocks are sent, a CommitDFU command (0x44) is sent to finalize the update.
//   If the update needs to be aborted, an AbortDFU command (0x45) can be sent at any time.

const LEGACY_FW_VERSION: u8 = 0xff;
const LEGACY_HW_VERSION: u8 = 0x00;

bind_interrupts!(struct Irqs {
    I2C1_IRQ => i2c::InterruptHandler<I2C1>;
});

#[repr(u8)]
pub enum DFUState {
    Idle = 0,
    Preparing = 1,
    Updating = 2,
    QueueFull = 3,
    ReadyToCommit = 4,
    CRCError = 5,
    DataLengthError = 6,
    WriteError = 7,
    ProtocolError = 8,
}

async fn get_dfu_state(crc_error: bool, data_length_error: bool) -> DFUState {
    let flash_writer_status = FLASH_WRITER_STATUS.lock().await;
    let flash_writer_state = flash_writer_status.state;
    let ready_for_more = !FLASH_WRITE_REQUEST_CHANNEL.is_full();

    match (
        flash_writer_state,
        crc_error,
        data_length_error,
        ready_for_more,
    ) {
        (_, true, _, _) => DFUState::CRCError,
        (_, _, true, _) => DFUState::DataLengthError,
        (FlashUpdateState::ProtocolError, _, _, _) => DFUState::ProtocolError,
        (FlashUpdateState::Idle | FlashUpdateState::Complete, _, _, _) => DFUState::Idle,
        (FlashUpdateState::Preparing, _, _, _) => DFUState::Preparing,
        (FlashUpdateState::WriteError, _, _, _) => DFUState::WriteError,
        (FlashUpdateState::Updating, _, _, false) => DFUState::QueueFull,
        (FlashUpdateState::Updating, _, _, _) => DFUState::Updating,
        (FlashUpdateState::ReadyToCommit, _, _, _) => DFUState::ReadyToCommit,
    }
}

async fn respond(device: &mut i2c_slave::I2cSlave<'_, I2C1>, data: &[u8]) {
    if let Err(e) = device.respond_and_fill(data, 0x00).await {
        error!("error while responding {}", e)
    }
}

#[task]
pub async fn i2c_secondary_task(r: I2CSecondaryResources) {
    info!("Starting I2C secondary task");
    let mut config = i2c_slave::Config::default();
    config.addr = I2C_ADDR as u16;
    let mut device = i2c_slave::I2cSlave::new(r.i2c, r.scl, r.sda, Irqs, config);
    let mut dfu_crc_error: bool = false;
    let mut data_length_error: bool = false;
    let mut host_watchdog_timeout_ms = 0u16; // Keep a local copy of the watchdog timeout

    let state = 0;

    info!("I2C secondary task initialized");

    loop {
        let mut buf = [0u8; FLASH_WRITE_BLOCK_SIZE + 10];
        match device.listen(&mut buf).await {
            Ok(i2c_slave::Command::GeneralCall(len)) => {
                error!("General call write received: {}", buf[..len]);
            }
            Ok(i2c_slave::Command::Read) => loop {
                match device.respond_to_read(&[state]).await {
                    Ok(x) => match x {
                        i2c_slave::ReadStatus::Done => break,
                        i2c_slave::ReadStatus::NeedMoreBytes => (),
                        i2c_slave::ReadStatus::LeftoverBytes(x) => {
                            info!("Left over bytes: {:?}", x);
                            break;
                        }
                    },
                    Err(e) => {
                        error!("Error responding to read: {:?}", e);
                    }
                }
            },
            Ok(i2c_slave::Command::Write(len)) => {
                if len < 2 {
                    error!("Write command too short: {=[u8]:02x}", &buf[..len]);
                    continue;
                }

                match buf[0] {
                    // Set hardware version
                    0x03 => {
                        if len != 5 {
                            error!("Invalid hardware version command length");
                            continue;
                        }
                        let hardware_version = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
                        info!("Setting hardware version to: {}", hardware_version);
                        set_hardware_version(hardware_version).await;
                    }
                    // Set Raspi power off/on
                    0x10 => {
                        match buf[1] {
                            0x00 => {
                                let inputs = INPUTS.lock().await;
                                if inputs.pg_5v {
                                    // Power off the Raspi
                                    info!("Powering off the Raspi");
                                    STATE_MACHINE_EVENT_CHANNEL
                                        .send(StateMachineEvents::Off)
                                        .await;
                                } else {
                                    error!("Raspi power is already off");
                                }
                            }
                            _ => {
                                error!("Invalid power state: {}", buf[1]);
                            }
                        }
                    }
                    // Set watchdog timeout
                    0x12 => {
                        if len != 3 {
                            // Need exactly 3 bytes for the timeout value
                            error!("Invalid watchdog timeout command length");
                        } else {
                            let timeout = u16::from_be_bytes([buf[1], buf[2]]);
                            info!("Setting watchdog timeout to {} ms", timeout);
                            STATE_MACHINE_EVENT_CHANNEL
                                .send(StateMachineEvents::SetHostWatchdogTimeout(timeout))
                                .await;
                            host_watchdog_timeout_ms = timeout; // Update local copy
                        }
                    }
                    // Set supercap power-on threshold voltage
                    0x13 => {
                        if len != 3 {
                            // Need exactly 3 bytes for the threshold value
                            error!("Invalid power-on threshold command length");
                        } else {
                            let scaled_threshold = u16::from_be_bytes([buf[1], buf[2]]);
                            let threshold: f32 = (scaled_threshold as f32 / 65535.0) * VSCAP_MAX_VALUE;
                            info!("Setting power-on threshold to {} V", threshold);
                            set_vscap_power_on_threshold(threshold).await;
                        }
                    }
                    // Set supercap power-off threshold voltage
                    0x14 => {
                        if len != 3 {
                            // Need exactly 3 bytes for the threshold value
                            error!("Invalid power-off threshold command length");
                        } else {
                            let scaled_threshold = u16::from_be_bytes([buf[1], buf[2]]);
                            let threshold: f32 = (scaled_threshold as f32 / 65535.0) * VSCAP_MAX_VALUE;
                            info!("Setting power-off threshold to {} V", threshold);
                            set_vscap_power_off_threshold(threshold).await;
                        }
                    }
                    // Set LED brightness
                    0x17 => {
                        let brightness = buf[1];
                        info!("Setting LED brightness to {}", brightness);
                        set_led_brightness(brightness).await;
                    }
                    // Set auto restart
                    0x18 => {
                        let auto_restart = buf[1] != 0;
                        info!("Setting auto restart to {}", auto_restart);
                        set_auto_restart(auto_restart).await;
                    }
                    // Set solo depleting timeout
                    0x19 => {
                        if buf.len() < 5 {
                            info!("Invalid solo depleting timeout data length");
                        } else {
                            let timeout_ms = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
                            info!("Setting solo depleting timeout to {} ms", timeout_ms);
                            set_solo_depleting_timeout_ms(timeout_ms).await;
                        }
                    }
                    // Set USB port enable state
                    0x1a => {
                        if len != 2 {
                            error!("Invalid USB port state command length");
                            continue;
                        }
                        let port_bits = buf[1] & 0x0F; // Mask to lower 4 bits only
                        info!("Setting USB port state to: 0x{:02x}", port_bits);
                        set_usb_port_state(port_bits).await;
                    }
                    // LED override
                    0x60 => {
                        let expected_len = 1 + LED_NUM_LEDS * 6;
                        if len != expected_len {
                            error!(
                                "Invalid LED override length: expected {}, got {}",
                                expected_len, len
                            );
                            continue;
                        }
                        if state_as_u8(&get_state_machine_state().await) != 4 {
                            // Only in OperationalCoOp
                            continue;
                        }
                        let mut cmds =
                            [LedOverrideCommand::default(); LED_NUM_LEDS];
                        for (i, cmd) in cmds.iter_mut().enumerate() {
                            let base = 1 + i * 6;
                            *cmd = LedOverrideCommand {
                                r: buf[base],
                                g: buf[base + 1],
                                b: buf[base + 2],
                                alpha: buf[base + 3],
                                transition_ms: u16::from_be_bytes([
                                    buf[base + 4],
                                    buf[base + 5],
                                ]),
                            };
                        }
                        LED_BLINKER_EVENT_CHANNEL
                            .send(LEDBlinkerEvents::SetOverrides(cmds))
                            .await;
                    }
                    // Initiate shutdown
                    0x30 => {
                        info!("Initiating shutdown");
                        STATE_MACHINE_EVENT_CHANNEL
                            .send(StateMachineEvents::Shutdown)
                            .await;
                    }
                    // Initiate standby shutdown
                    0x31 => {
                        info!("Initiating standby shutdown");
                        STATE_MACHINE_EVENT_CHANNEL
                            .send(StateMachineEvents::StandbyShutdown)
                            .await;
                    }
                    // Start DFU process
                    0x40 => {
                        // Message payload is an u32 with the size of the firmware binary
                        if len < 5 {
                            error!("Invalid DFU start command length");
                            data_length_error = true;
                            continue;
                        }
                        let size = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
                        info!("Starting DFU process");
                        dfu_crc_error = false;
                        data_length_error = false;
                        FLASH_WRITE_REQUEST_CHANNEL
                            .send(FlashWriteCommand::StartUpdate { total_size: size })
                            .await;
                    }
                    // Upload a block of DFU data
                    0x43 => {
                        if len < 10 {
                            error!("Invalid DFU upload block command length");
                            data_length_error = true;
                            continue;
                        }
                        if dfu_crc_error || data_length_error {
                            // If there was a CRC error or block length error, skip processing
                            error!("Skipping DFU block upload due to previous errors");
                            continue;
                        }
                        data_length_error = false;
                        let crc_checksum = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
                        let payload = &buf[5..len];
                        let block_num = u16::from_be_bytes([buf[5], buf[6]]);
                        let block_length = u16::from_be_bytes([buf[7], buf[8]]);
                        let dfu_data = &buf[9..len].to_vec();

                        // Verify the CRC32 checksum
                        let crc = Crc::<u32>::new(&CRC_32_ISO_HDLC);
                        let calculated_crc = crc.checksum(payload);

                        if calculated_crc != crc_checksum {
                            error!(
                                "DFU block CRC mismatch: expected 0x{:08x}, got 0x{:08x}",
                                crc_checksum, calculated_crc
                            );
                            dfu_crc_error = true;
                            continue;
                        }
                        dfu_crc_error = false;

                        // Validate the block length
                        if block_length as usize != dfu_data.len() {
                            error!(
                                "DFU block length mismatch: expected {}, got {}",
                                block_length,
                                dfu_data.len()
                            );
                            data_length_error = true;
                            continue;
                        }
                        debug!(
                            "Uploading DFU block: block_num = {}, data length = {}",
                            block_num,
                            dfu_data.len()
                        );

                        FLASH_WRITE_REQUEST_CHANNEL
                            .send(FlashWriteCommand::WriteBlock {
                                block_num,
                                data: dfu_data.clone(),
                            })
                            .await;
                    }
                    // Commit the DFU update
                    0x44 => {
                        if dfu_crc_error || data_length_error {
                            // If there was a CRC error or block length error, skip processing
                            error!("Skipping DFU commit due to previous errors");
                            continue;
                        }
                        info!("Committing DFU update");
                        FLASH_WRITE_REQUEST_CHANNEL
                            .send(FlashWriteCommand::Commit)
                            .await;
                    }
                    // Abort the DFU update
                    0x45 => {
                        info!("Aborting DFU update");
                        FLASH_WRITE_REQUEST_CHANNEL
                            .send(FlashWriteCommand::Abort)
                            .await;
                    }
                    // Set VIN correction scale
                    0x50 => {
                        // Get value from the next 4 bytes
                        if len != 6 {
                            error!("Invalid VIN correction scale command length");
                            continue;
                        }
                        let value = f32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
                        info!("Setting VIN correction scale to {}", value);
                        set_vin_correction_scale(value).await;
                    }
                    // Set VSCAP correction scale
                    0x51 => {
                        // Get value from the next 4 bytes
                        if len != 6 {
                            error!("Invalid VSCAP correction scale command length");
                            continue;
                        }
                        let value = f32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
                        info!("Setting VSCAP correction scale to {}", value);
                        set_vscap_correction_scale(value).await;
                    }
                    // Set IIN correction scale
                    0x52 => {
                        // Get value from the next 4 bytes
                        if len != 6 {
                            error!("Invalid IIN correction scale command length");
                            continue;
                        }
                        let value = f32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
                        info!("Setting IIN correction scale to {}", value);
                        set_iin_correction_scale(value).await;
                    }
                    x => error!("Invalid Write command: {:02x}", x),
                }
            }
            Ok(i2c_slave::Command::WriteRead(_)) => {
                let inputs = INPUTS.lock().await;
                match buf[0] {
                    // Query legacy hardware version
                    0x01 => respond(&mut device, &[LEGACY_HW_VERSION]).await,
                    // Query legacy firmware version
                    0x02 => respond(&mut device, &[LEGACY_FW_VERSION]).await,
                    // Query hardware version
                    0x03 => {
                        let hardware_version = get_hardware_version().await;
                        let version_bytes = hardware_version.to_be_bytes();
                        respond(&mut device, &version_bytes).await
                    }
                    // Query firmware version
                    0x04 => respond(&mut device, &FW_VERSION).await,
                    // Query Raspi power state
                    0x10 => respond(&mut device, &[inputs.pg_5v as u8]).await,
                    // Query watchdog timeout
                    0x12 => {
                        let timeout = host_watchdog_timeout_ms;
                        let timeout_bytes = timeout.to_be_bytes();
                        respond(&mut device, &timeout_bytes).await
                    }
                    // Query power-on threshold voltage
                    0x13 => {
                        let threshold = get_vscap_power_on_threshold().await;
                        let scaled_threshold = ((threshold / VSCAP_MAX_VALUE) * 65535.0) as u16;
                        let threshold_bytes = scaled_threshold.to_be_bytes();
                        respond(&mut device, &threshold_bytes).await
                    }
                    // Query power-off threshold voltage
                    0x14 => {
                        let threshold = get_vscap_power_off_threshold().await;
                        debug!("power off threshold: {}", threshold);
                        let scaled_threshold = ((threshold / VSCAP_MAX_VALUE) * 65535.0) as u16;
                        debug!("power off threshold scaled: {}", scaled_threshold);
                        let threshold_bytes = scaled_threshold.to_be_bytes();
                        respond(&mut device, &threshold_bytes).await
                    }
                    // Query state machine state
                    0x15 => {
                        let state = get_state_machine_state().await;
                        let state_value = state_as_u8(&state);
                        respond(&mut device, &[state_value]).await
                    }
                    // Query watchdog elapsed time (always returns 0x00)
                    0x16 => respond(&mut device, &[0]).await,
                    // Query LED brightness setting
                    0x17 => {
                        let brightness = get_led_brightness().await;
                        respond(&mut device, &[brightness]).await
                    }
                    // Query auto restart setting
                    0x18 => {
                        let auto_restart = get_auto_restart().await;
                        respond(&mut device, &[auto_restart as u8]).await
                    }
                    // Query solo depleting timeout
                    0x19 => {
                        let timeout_ms = get_solo_depleting_timeout_ms().await;
                        let bytes = timeout_ms.to_be_bytes();
                        respond(&mut device, &bytes).await
                    }
                    // Query USB port enable state
                    0x1a => {
                        let port_bits = get_usb_port_state().await;
                        respond(&mut device, &[port_bits]).await
                    }
                    // Query DC IN voltage
                    0x20 => {
                        let voltage = inputs.vin;
                        let voltage_bytes =
                            ((65535.0 * voltage / VIN_MAX_VALUE) as u16).to_be_bytes();
                        respond(&mut device, &voltage_bytes).await
                    }
                    // Query supercap voltage
                    0x21 => {
                        let voltage = inputs.vscap;
                        let voltage_bytes =
                            ((65536.0 * voltage / VSCAP_MAX_VALUE) as u16).to_be_bytes();
                        respond(&mut device, &voltage_bytes).await
                    }
                    // Query DC IN current
                    0x22 => {
                        let current = inputs.iin;
                        let current_bytes =
                            ((65535.0 * current / IIN_MAX_VALUE) as u16).to_be_bytes();
                        respond(&mut device, &current_bytes).await
                    }
                    // Query MCU temperature
                    0x23 => {
                        let temp = inputs.mcu_temp;
                        let temp_bytes = ((65535.0 * (temp - MIN_TEMPERATURE_VALUE)
                            / (MAX_TEMPERATURE_VALUE - MIN_TEMPERATURE_VALUE))
                            as u16)
                            .to_be_bytes();
                        respond(&mut device, &temp_bytes).await
                    }
                    // Query PCB temperature
                    0x24 => {
                        let temp = inputs.pcb_temp;
                        let temp_bytes = ((65535.0 * (temp - MIN_TEMPERATURE_VALUE)
                            / (MAX_TEMPERATURE_VALUE - MIN_TEMPERATURE_VALUE))
                            as u16)
                            .to_be_bytes();
                        respond(&mut device, &temp_bytes).await
                    }
                    // Query device unique ID (8 bytes from flash memory)
                    0x25 => {
                        let mut unique_id = [0u8; 8];
                        let mut flash = embassy_rp::flash::Flash::<embassy_rp::peripherals::FLASH, embassy_rp::flash::Blocking, { 2 * 1024 * 1024 }>::new_blocking(unsafe { embassy_rp::peripherals::FLASH::steal() });
                        let _ = flash.blocking_unique_id(&mut unique_id);
                        respond(&mut device, &unique_id).await
                    }
                    // Read DFU status
                    0x41 => {
                        let dfu_state = get_dfu_state(dfu_crc_error, data_length_error).await;
                        respond(&mut device, &[dfu_state as u8]).await
                    }
                    // Read number of blocks written
                    0x42 => {
                        let blocks_written = FLASH_WRITER_STATUS.lock().await.blocks_received;
                        let blocks_written_bytes = blocks_written.to_be_bytes();
                        respond(&mut device, &blocks_written_bytes).await
                    }
                    // VIN Correction Scale
                    0x50 => {
                        // HALPI2 devices use little-endian for floating point values.
                        // Convert the f32 value to bytes accordingly.
                        let value = get_vin_correction_scale().await;
                        let bytes = value.to_le_bytes();
                        respond(&mut device, &bytes).await
                    }
                    // VSCAP Correction Scale
                    0x51 => {
                        let value = get_vscap_correction_scale().await;
                        let bytes = value.to_le_bytes();
                        respond(&mut device, &bytes).await
                    }
                    // IIN Correction Scale
                    0x52 => {
                        let value = get_iin_correction_scale().await;
                        let bytes = value.to_le_bytes();
                        respond(&mut device, &bytes).await
                    }
                    x => error!("Invalid Write Read command: 0x{:02x}", x),
                }
            }
            Err(e) => error!("{}", e),
        }
        // Update watchdog on any I2C activity
        STATE_MACHINE_EVENT_CHANNEL
            .send(StateMachineEvents::HostWatchdogPing)
            .await;
    }
}
