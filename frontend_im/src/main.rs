use disk::JsDiskImage;
use floppy::load_floppy_image;
use snow_core::emulator::comm::{EmulatorCommand, EmulatorEvent, EmulatorStatus, UserMessageType};
use snow_core::emulator::{Emulator, MouseMode};
use snow_core::mac::{ExtraROMs, MacModel, MacMonitor};
use snow_core::tickable::Tickable;
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::cdrom::CdromManager;
use crate::floppy_manager::FloppyManager;

mod audio;
mod cdrom;
mod disk;
mod floppy;
mod floppy_manager;
mod framebuffer;
mod input;
mod js_api;
mod removable_media;
mod resources;

fn main() {
    let mut args = pico_args::Arguments::from_env();
    let rom_path: String = args.value_from_str("--rom").unwrap();
    let disk_names: Vec<String> = args.values_from_str("--disk").unwrap();
    let floppy_names: Vec<String> = args.values_from_str("--floppy").unwrap_or_default();
    let cdrom_names: Vec<String> = args.values_from_str("--cdrom").unwrap_or_default();
    let bluescsi_dir: Option<String> = args.opt_value_from_str("--bluescsi-dir").unwrap();
    let bluescsi_send_dir: Option<String> = args.opt_value_from_str("--bluescsi-send-dir").unwrap();
    let printer_output_dir: Option<String> =
        args.opt_value_from_str("--printer-output-dir").unwrap();
    let gestalt_id: u32 = args.value_from_str("--gestalt-id").unwrap();
    let mac_model_modifier: Option<String> =
        args.opt_value_from_str("--mac-model-modifier").unwrap();
    let ram_size: usize = args.value_from_str("--ram-size").unwrap();
    let monitor_id: Option<String> = args.opt_value_from_str("--monitor").unwrap();
    let extra_rom_paths: Vec<String> = args.values_from_str("--extra-rom").unwrap_or_default();
    let pram_path: Option<String> = args.opt_value_from_str("--pram").unwrap();
    let debug_log = args.contains("--debug-log");
    let mouse_mode = if args.contains("--use-mouse-deltas") {
        MouseMode::RelativeHw
    } else {
        MouseMode::Absolute
    };

    let default_log_filter = if debug_log { "trace" } else { "info" };
    let log_format = env_logger::fmt::ConfigurableFormat::default();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(default_log_filter))
        .format(move |buffer, record| {
            // Resource capture uses breakpoints internally; hide their hit logs.
            if record.args().to_string().starts_with("Breakpoint hit") {
                return Ok(());
            }
            log_format.format(buffer, record)
        })
        .target(env_logger::Target::Stderr)
        .init();

    let rom_data = std::fs::read(&rom_path).expect("Failed to read ROM");

    let model = model_from_gestalt(gestalt_id, mac_model_modifier.as_deref())
        .unwrap_or_else(|| panic!("Unknown gestalt ID {} (no matching Snow model)", gestalt_id));
    if !model.ram_size_options().contains(&ram_size) {
        panic!(
            "Unsupported RAM size {} for {} (default {})",
            ram_size,
            model,
            model.ram_size_default()
        );
    }
    let monitor = monitor_id.map(|id| match id.as_str() {
        "RGB12" => MacMonitor::RGB12,
        "HiRes14" => MacMonitor::HiRes14,
        "RGB16" => MacMonitor::RGB16,
        "RGB21" => MacMonitor::RGB21,
        "PortraitBW" => MacMonitor::PortraitBW,
        _ => panic!("Unknown monitor ID '{}'", id),
    });

    let mut extra_rom_data = Vec::new();
    for rom_path in extra_rom_paths {
        let data = std::fs::read(&rom_path)
            .unwrap_or_else(|err| panic!("Failed to read extra ROM '{}': {}", rom_path, err));
        extra_rom_data.push((rom_path, data));
    }
    let mut extra_roms = Vec::new();
    for (rom_path, data) in &extra_rom_data {
        let data_ref = data.as_slice();
        let rom = match rom_path.as_str() {
            "mac-ii-display-card.rom" => ExtraROMs::Toby(data_ref),
            "mac-ii-display-card-8-24.rom" => ExtraROMs::MDC12(data_ref),
            "se30-video.rom" => ExtraROMs::SE30Video(data_ref),
            "extension.rom" => ExtraROMs::ExtensionROM(data_ref),
            _ => panic!("Unknown extra ROM '{}'", rom_path),
        };
        extra_roms.push(rom);
    }
    let fpu_enabled = false;
    let (mut emulator, frame_receiver) = Emulator::new_with_extra(
        &rom_data,
        &extra_roms,
        model,
        monitor,
        mouse_mode,
        Some(ram_size),
        None,
        // We don't expose a separate PPMU option, so just trigger it for the
        // FDHD model.
        model == MacModel::MacIIFDHD,
        fpu_enabled,
        None,
        None,
        None, // iie_card
    )
    .expect("Failed to create emulator");
    if let Some(pram_path) = pram_path {
        emulator.persist_pram(Path::new(&pram_path));
    }
    emulator.set_pram_logging(debug_log);
    if js_api::resources::enabled() {
        let mut resources = resources::ResourceObserver::new(model, rom_data);
        emulator.set_breakpoint_handler(resources.breakpoints(), move |regs, ram, dirty_data| {
            resources.observe(regs, ram, dirty_data);
            resources.breakpoints()
        });
    }
    emulator.set_shared_dirs(
        bluescsi_dir.map(std::path::PathBuf::from),
        bluescsi_send_dir.map(std::path::PathBuf::from),
    );

    let mut next_disk_scsi_id = 0;
    let mut occupied_scsi_ids = [false; 7];
    for disk_name in disk_names {
        match JsDiskImage::open(&disk_name) {
            Ok(disk) => match emulator.attach_disk_image_at(Box::new(disk), next_disk_scsi_id) {
                Ok(_) => {
                    occupied_scsi_ids[next_disk_scsi_id] = true;
                    next_disk_scsi_id += 1;
                }
                Err(err) => {
                    log::error!("Failed to attach SCSI disk '{}': {}", disk_name, err);
                }
            },
            Err(err) => {
                log::error!("Failed to open SCSI disk '{}': {}", disk_name, err);
            }
        }
    }

    let mut cdrom_manager = CdromManager::new(&mut emulator, next_disk_scsi_id, cdrom_names);
    if cdrom_manager.is_some() {
        occupied_scsi_ids[next_disk_scsi_id] = true;
    }
    if let Some(printer_output_dir) = printer_output_dir.filter(|dir| !dir.is_empty()) {
        if !model.has_scsi() {
            log::warn!(
                "Skipping LaserWriter IISC printer: {} does not have SCSI",
                model
            );
        } else if let Some(printer_scsi_id) = PRINTER_SCSI_SCAN_ORDER
            .iter()
            .copied()
            .find(|id| !occupied_scsi_ids[*id])
        {
            emulator.attach_printer(printer_scsi_id, printer_output_dir.into());
            occupied_scsi_ids[printer_scsi_id] = true;
            log::info!(
                "Attached LaserWriter IISC printer at SCSI ID #{}",
                printer_scsi_id
            );
        } else {
            log::warn!("Skipping LaserWriter IISC printer: no free SCSI ID");
        }
    }
    let audio_provider = Arc::new(Mutex::new(audio::JsAudioProvider::new()));
    emulator
        .set_audio_provider(audio_provider)
        .expect("Failed to initialize audio");
    log::info!(
        "Initialized {} SCSI devices",
        occupied_scsi_ids
            .iter()
            .filter(|occupied| **occupied)
            .count()
    );

    let cmd_sender = emulator.create_cmd_sender();
    let event_recv = emulator.create_event_recv();
    let mut floppy_manager = FloppyManager::new(cmd_sender.clone());
    let mut floppy_drive = 0usize;
    for floppy_name in floppy_names {
        if floppy_drive >= 3 {
            js_api::runtime::report_error(&format!(
                "Failed to insert floppy '{}': no free drive (max 3)",
                floppy_name
            ));
            continue;
        }
        match load_floppy_image(&floppy_name) {
            Ok(img) => {
                if let Err(err) = cmd_sender.send(EmulatorCommand::InsertFloppyImage(
                    floppy_drive,
                    Box::new(img),
                    false,
                )) {
                    js_api::runtime::report_error(&format!(
                        "Failed to insert floppy '{}': {}",
                        floppy_name, err
                    ));
                } else {
                    floppy_drive += 1;
                }
            }
            Err(err) => {
                js_api::runtime::report_error(&format!(
                    "Failed to open floppy '{}': {}",
                    floppy_name, err
                ));
            }
        }
    }
    cmd_sender.send(EmulatorCommand::Run).unwrap();

    let mut framebuffer_sender = framebuffer::Sender::new(frame_receiver);
    let input_receiver = input::Receiver::new(cmd_sender.clone(), mouse_mode);
    let mut last_clipboard_text = None;
    let mut last_status: Option<Box<EmulatorStatus>> = None;
    loop {
        js_api::runtime::check_for_periodic_tasks();
        input_receiver.tick();

        while let Ok(event) = event_recv.try_recv() {
            match event {
                EmulatorEvent::Status(status) => {
                    js_api::runtime::update_emulator_stats(&js_api::runtime::EmulatorStats {
                        effective_speed: Some(status.effective_speed),
                    });
                    last_status = Some(status);
                    cmd_sender.send(EmulatorCommand::ReadScrapText).unwrap();
                }
                EmulatorEvent::ScrapText(Some(text))
                    if !text.is_empty() && last_clipboard_text.as_ref() != Some(&text) =>
                {
                    log::info!("Updating host clipboard from emulator scrap");
                    js_api::clipboard::set_text(&text);
                    last_clipboard_text = Some(text);
                }
                EmulatorEvent::UserMessage(message_type, message) => match message_type {
                    UserMessageType::Error => js_api::runtime::report_error(&message),
                    UserMessageType::Warning => log::warn!("{}", message),
                    UserMessageType::Notice | UserMessageType::Success => {
                        log::info!("{}", message);
                    }
                },
                _ => {}
            }
        }

        if let Some(cdrom_manager) = cdrom_manager.as_mut() {
            cdrom_manager.tick(&mut emulator, last_status.as_deref());
        }
        floppy_manager.tick(&mut emulator, last_status.as_deref());

        if let Err(e) = emulator.tick(1, ()) {
            js_api::runtime::report_error(&format!("Emulator tick error: {:#}", e));
            break;
        }

        framebuffer_sender.tick();
    }
}

const GESTALT_MODEL_MAP: &[(u32, MacModel)] = &[
    (1, MacModel::Early128K),
    (2, MacModel::Early512K),
    (3, MacModel::Early512Ke),
    (4, MacModel::Plus),
    (5, MacModel::SE),
    (6, MacModel::MacII),
    (7, MacModel::MacIIx),
    (8, MacModel::MacIIcx),
    (9, MacModel::SE30),
    (10, MacModel::Portable),
    (17, MacModel::Classic),
    (19, MacModel::LC),
    (27, MacModel::LCIII),
    (37, MacModel::LCII),
    (22, MacModel::Quadra700),
    (35, MacModel::Quadra800),
    (89, MacModel::LC475),
];

const PRINTER_SCSI_SCAN_ORDER: [usize; 7] = [4, 3, 2, 1, 0, 6, 5];

fn model_from_gestalt(gestalt_id: u32, modifier: Option<&str>) -> Option<MacModel> {
    let model = GESTALT_MODEL_MAP
        .iter()
        .find(|(id, _)| *id == gestalt_id)
        .map(|(_, model)| *model)?;

    match (model, modifier) {
        (MacModel::SE, Some("FDHD")) => Some(MacModel::SeFdhd),
        (MacModel::MacII, Some("FDHD")) => Some(MacModel::MacIIFDHD),
        (_, Some(_)) => None, // Unknown modifier
        _ => Some(model),
    }
}
