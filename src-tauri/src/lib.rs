mod backs;
mod check;
mod colorize;
mod commands;
mod dates;
mod db;
mod exif;
mod face_commands;
mod faces;
mod gazetteer;
mod grouping;
mod hash;
mod heic;
mod icc;
mod imaging;
mod matching;
mod mcp;
mod ml;
mod models;
mod negative;
mod organize;
mod people;
mod pipeline;
mod places;
mod regions;
mod scan;
mod snapshots;
mod split;
mod state;
mod thumbnails;
mod tonemap;
mod touching;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

use tauri::Manager;

use state::{AppState, Settings};

#[tauri::command]
fn ping() -> String {
    "pong".into()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .setup(|app| {
            use tauri_plugin_log::{Target, TargetKind};
            app.handle().plugin(
                tauri_plugin_log::Builder::default()
                    .level(log::LevelFilter::Info)
                    // Loading one model writes about a thousand lines at Info.
                    .level_for("ort", log::LevelFilter::Warn)
                    // It reports every request of an agent.
                    .level_for("rmcp", log::LevelFilter::Warn)
                    // It reports every file without EXIF as an error; real
                    // failures come back as errors of the calls.
                    .level_for("little_exif", log::LevelFilter::Off)
                    // Persist to a rotating file in the OS log dir so users can
                    // send it for debugging, while still mirroring to stdout.
                    .max_file_size(5_000_000)
                    .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepSome(3))
                    .targets([
                        Target::new(TargetKind::Stdout),
                        Target::new(TargetKind::LogDir {
                            file_name: Some("photo-archiver".into()),
                        }),
                    ])
                    .build(),
            )?;

            // Route panics into the log so crashes are captured in the file too.
            let default_hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                log::error!("panic: {info}");
                default_hook(info);
            }));

            if let Ok(log_dir) = app.path().app_log_dir() {
                log::info!(
                    "photo-archiver v{} starting; logs at {}",
                    env!("CARGO_PKG_VERSION"),
                    log_dir.join("photo-archiver.log").display()
                );
            }

            let data_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data_dir)?;
            std::fs::create_dir_all(data_dir.join("thumbnails"))?;

            let pool = tauri::async_runtime::block_on(db::init_pool(&data_dir))
                .map_err(|e| e.to_string())?;

            let source_dir = tauri::async_runtime::block_on(db::get_setting(&pool, "source_dir"))
                .map_err(|e| e.to_string())?
                .map(PathBuf::from);
            let output_dir = tauri::async_runtime::block_on(db::get_setting(&pool, "output_dir"))
                .map_err(|e| e.to_string())?
                .map(PathBuf::from);
            let thumbnail_size =
                tauri::async_runtime::block_on(db::get_setting(&pool, "thumbnail_size"))
                    .map_err(|e| e.to_string())?
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(400);
            let archive_format =
                tauri::async_runtime::block_on(db::get_setting(&pool, "archive_format"))
                    .map_err(|e| e.to_string())?
                    .map_or_else(Default::default, |v| imaging::ArchiveFormat::parse(&v));

            app.manage(AppState {
                db: pool,
                settings: Mutex::new(Settings {
                    source_dir,
                    output_dir,
                    thumbnail_size,
                    archive_format,
                }),
                data_dir,
                running: AtomicBool::new(false),
                cancel: AtomicBool::new(false),
                current_task: Mutex::new(None),
                busy: Mutex::new(HashSet::new()),
                thumb_slots: tokio::sync::Semaphore::new(
                    std::thread::available_parallelism()
                        .map_or(2, |n| n.get())
                        .min(8),
                ),
            });
            app.manage(mcp::Server::default());
            tauri::async_runtime::spawn(mcp::resume(app.handle().clone()));

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            ping,
            commands::get_settings,
            commands::convertible_photos,
            commands::pick_source_folder,
            commands::set_source_folder,
            commands::scan_source,
            commands::list_images,
            commands::image_stats,
            commands::list_image_ids,
            commands::get_thumbnail,
            commands::looks_like_negative,
            commands::archive_depth,
            commands::start_batch,
            commands::cancel_task,
            commands::list_tasks,
            commands::image_timeline,
            commands::bulk_rotate,
            commands::bulk_mirror,
            commands::manual_crop,
            commands::detect_regions,
            commands::split_scan,
            commands::rejoin_scan,
            commands::update_image,
            commands::bulk_update,
            commands::bulk_delete,
            commands::link_back,
            commands::pair_backs,
            commands::unlink_back,
            commands::set_people,
            commands::add_people,
            commands::remove_people,
            commands::rename_person,
            commands::people_on,
            commands::set_place,
            commands::bulk_set_place,
            commands::places_on,
            commands::suggest_places,
            commands::parse_position,
            commands::move_place,
            commands::rename_place,
            commands::set_folder,
            commands::set_review,
            commands::undo_image,
            commands::clear_history,
            commands::clean_up_good,
            commands::go_to_step,
            commands::get_image,
            commands::redo_image,
            commands::reset_images,
            commands::get_variant,
            commands::scan_duplicates,
            commands::find_duplicates,
            commands::check_archive,
            commands::pick_output_folder,
            commands::update_settings,
            commands::list_models,
            commands::models_dir,
            commands::log_dir,
            commands::open_log_dir,
            commands::open_output_dir,
            commands::reveal_image,
            commands::download_models,
            face_commands::face_overview,
            face_commands::faces_todo,
            face_commands::forget_faces,
            face_commands::suggest_names,
            face_commands::name_face,
            face_commands::unname_face,
            face_commands::face_groups,
            face_commands::get_face_crop,
            face_commands::ignore_faces,
            face_commands::name_faces,
            face_commands::photo_faces,
            mcp::agent_access,
            mcp::set_agent_access,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
