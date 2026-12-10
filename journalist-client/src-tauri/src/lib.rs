use app_state::AppStateHandle;
use chrono::{DateTime, Utc};
use clap::Parser as _;
use commands::{
    admin::{
        force_rotate_journalist_id_pk, force_rotate_msg_pk, force_rotate_sentinel_id_pk,
        get_logging_sessions_timeline, get_logs, get_public_info, get_trust_anchor_digests,
        get_vault_keys,
    },
    backup::{eject_backup_volume, get_backup_checks, perform_backup},
    chats::{
        burst_cover_messages, check_message_length, get_chats, get_users, mark_as_read,
        mark_as_unread, set_custom_expiry, submit_message, update_user_alias_and_description,
        update_user_status,
    },
    profiles::get_profiles,
    vaults::{
        get_colocated_password, get_vault_state, send_notification, soft_lock_vault,
        unlock_soft_locked_vault, unlock_vault,
    },
};
use logging::JournalistClientLogLayer;
use model::Profiles;
use notifications::start_notification_service;
use std::process::{Child, Command};
use std::{fs::File, path::Path, thread};
use tauri::{App, Manager as _};
use tauri_plugin_dialog::{DialogExt as _, MessageDialogKind};
use tracing_subscriber::{layer::SubscriberExt as _, util::SubscriberInitExt as _};

use cli::Cli;

use crate::commands::{
    admin::{
        exit_app, get_created_timestamp_of_executable, launch_new_instance,
        update_journalist_status,
    },
    backup::{
        get_backup_contact_candidate_statuses, get_backup_contacts, get_backup_history,
        set_backup_contacts, unwrap_backup_secret_share,
    },
    group_messaging::{
        create_group, get_group_with_messages, get_groups_and_messages, modify_group,
        send_group_message, update_group_messages_read_status, user_typing,
    },
};

mod app_state;
mod cli;
mod commands;
mod error;
mod logging;
mod model;
mod notifications;
mod tasks;

fn fail_setup_with_message(app: &mut App, message: &str) -> Result<(), Box<dyn std::error::Error>> {
    app.dialog()
        .message(message)
        .kind(MessageDialogKind::Error)
        .title("Error")
        .blocking_show();

    Err(message.to_string().into())
}

fn handle_profiles(profiles_path: impl AsRef<Path>) -> anyhow::Result<Profiles> {
    // If profile env variable is set (in the case of Prod an Beta builds), prefer these.
    let profiles = if let Some(profiles_env) = option_env!("BUILT_IN_PROFILES") {
        serde_json::from_str::<Profiles>(profiles_env)?
    } else {
        // In dev environments, rely on profiles from local filesystem.
        let profiles_file = File::open(profiles_path.as_ref())?;
        serde_json::from_reader::<File, Profiles>(profiles_file)?
    };

    Ok(profiles)
}

pub fn launch_tauri_instance() -> Child {
    let current_executable_path = std::env::current_exe().expect("get path to current executable");

    Command::new(current_executable_path)
        .arg("--launch-tauri-instance") // very important (TODO ideally use the definition in cli.rs)
        .spawn()
        .expect("failed to launch another Sentinel instance")
}

/// We use created timestamp (i.e. when the app was released not when the users machine
/// picked it up, which would be modified()) to ensure that we as developers only have 48 hours
/// to wait before we can safely release breaking API changes etc. Otherwise, we'd be at the
/// mercy of when users operate their machines.
pub fn get_created_timestamp_of_exe() -> anyhow::Result<DateTime<Utc>> {
    let current_executable_path = std::env::current_exe()?;
    let metadata = std::fs::metadata(current_executable_path)?;
    let created = metadata.created()?;
    Ok(created.into())
}

fn run_tauri(cli: Cli) {
    tauri::Builder::default()
        .plugin(tauri_plugin_window_state::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(move |app| {
            let config_dir = app.path().app_data_dir()?;

            let app_name = format!("{} (Secure Messaging)", app.package_info().name);

            let notifications = start_notification_service(app.app_handle(), app_name.clone());
            let app_state =
                AppStateHandle::new(app.handle().clone(), notifications, cli.no_background_tasks);

            tracing_subscriber::registry()
                .with(JournalistClientLogLayer::new(app_state.logs.clone()))
                .init();

            if let Err(e) = std::fs::create_dir_all(&config_dir) {
                return fail_setup_with_message(
                    app,
                    &format!("Failed to create application config directory: {e:?}"),
                );
            }

            let profiles_path = &config_dir.join("profiles.json");

            let profiles = match handle_profiles(profiles_path) {
                Ok(profiles) => profiles,
                Err(e) => {
                    return fail_setup_with_message(app, &format!("Failed to load profiles: {e:?}"))
                }
            };

            app.manage(app_state);
            app.manage(profiles);

            let main_window = app
                .get_webview_window("main")
                .expect("Could not get main window during setup");

            main_window
                .show()
                .expect("Could not show main window during setup");
            main_window
                .set_focus()
                .expect("Could not focus main window during setup");

            #[cfg(target_os = "macos")]
            {
                let current_executable_path = std::env::current_exe().expect("get path to current executable");
                let current_executable_path = current_executable_path.as_path();

                let mut app_path = std::path::PathBuf::new();
                for component in current_executable_path.components() {
                    app_path.push(component.as_os_str());
                    if let Some(s) = component.as_os_str().to_str() {
                        if s.ends_with(".app") {
                            break;
                        }
                    }
                }
                let current_app_path = app_path.as_path();

                // if current_executable_path != current_app_path {
                    // get the last part of the executable path (should be `journalist-client`)
                    let executable_login_item_name =
                        current_executable_path.components().next_back().unwrap().as_os_str().to_string_lossy();
                    // attempt to remove any existing login item pointing to the binary
                    let _ = Command::new("osascript")
                        .arg("-e")
                        .arg(format!(
                            "tell application \"System Events\" to delete (login items whose name is \"{}\")",
                            executable_login_item_name
                        )).output();
                // }

                let login_items_result = Command::new("osascript")
                    .arg("-e")
                    .arg(format!(
                        "tell application \"System Events\" to make login item at end with properties {{path:\"{}\"}}",
                        current_app_path.display()
                    ))
                    .output()
                    .map(|output| {
                        if !output.status.success() {
                            Err(format!(
                                "osascript failed with status {:?} and stderr: {}",
                                output.status,
                                String::from_utf8_lossy(&output.stderr)
                            ))
                        } else {
                            Ok(())
                        }
                    });

                match login_items_result {
                    Ok(_) => tracing::info!("Successfully added to 'login items'"),
                    Err(e) => tracing::warn!("Failed to add to 'login items' {:?}", e)
                }
            }

            Ok(())
        })
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            get_vault_state,
            get_users,
            get_chats,
            unlock_vault,
            get_backup_checks,
            perform_backup,
            eject_backup_volume,
            get_backup_contacts,
            get_backup_contact_candidate_statuses,
            get_backup_history,
            set_backup_contacts,
            unwrap_backup_secret_share,
            get_colocated_password,
            get_profiles,
            submit_message,
            force_rotate_journalist_id_pk,
            force_rotate_msg_pk,
            force_rotate_sentinel_id_pk,
            get_public_info,
            update_journalist_status,
            check_message_length,
            mark_as_read,
            mark_as_unread,
            set_custom_expiry,
            update_user_status,
            update_user_alias_and_description,
            get_logging_sessions_timeline,
            get_logs,
            burst_cover_messages,
            get_trust_anchor_digests,
            get_vault_keys,
            launch_new_instance,
            send_notification,
            soft_lock_vault,
            unlock_soft_locked_vault,
            exit_app,
            get_created_timestamp_of_executable,
            // Group messaging
            send_group_message,
            user_typing,
            create_group,
            modify_group,
            get_group_with_messages,
            get_groups_and_messages,
            update_group_messages_read_status,
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                window
                    .hide()
                    .expect("Could not hide main window, when CloseRequested");
            }
        })
        .build(tauri::generate_context!())
        .expect("Build tauri application")
        .run(
            #[cfg(target_os = "macos")] // the below Reopen event is only relevant on macOS
            |app_handle, event| {
                if let tauri::RunEvent::Reopen { .. } = event {
                    // Reopen is when the dock icon is clicked
                    app_handle
                        .get_webview_window("main")
                        .expect("Could not get main window on Reopen event")
                        .show()
                        .expect("Could not show main window on Reopen event");
                }
            },
            #[cfg(not(target_os = "macos"))]
            |_, _| {},
        );
}

fn run_daemon() {
    while launch_tauri_instance().wait().unwrap().success() {
        let seconds_to_wait = 3;
        println!(
            "Sentinel Tauri instance exited, re-launching in {} seconds...",
            seconds_to_wait
        );
        thread::sleep(std::time::Duration::from_secs(seconds_to_wait));
        println!("Re-started Sentinel Tauri instance");
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let cli = Cli::parse();

    if cli.launch_tauri_instance {
        run_tauri(cli)
    } else {
        run_daemon();
    }
}
