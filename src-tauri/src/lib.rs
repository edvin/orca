// --- Content-Security-Policy (see `tauri.conf.json`) ---
//
// The `connect-src` in tauri.conf.json reads:
//
//   'self' ipc: tauri:
//   http://127.0.0.1:9477 ws://127.0.0.1:9477
//   https://hub.docker.com https://registry-1.docker.io
//   https://api.anthropic.com https://api.openai.com
//   https://api.github.com
//   https: wss:
//
// Trade-offs:
//
// * Plain `http:` / `ws:` wildcards were dropped. The only plaintext
//   origin allowed is the loopback daemon on port 9477 — any other
//   insecure origin would let a MITM on a shared network inject data
//   into the renderer.
//
// * `https:` and `wss:` wildcards remain. Remote-host support is a
//   first-class feature: users can point Orca at any daemon reachable
//   over TLS, and the CSP cannot enumerate those up front. The
//   explicit hostnames listed above are redundant under `https:` but
//   kept as in-source documentation of the known call destinations.
//
// If we ever drop remote-host support, narrow `https:` / `wss:` to the
// enumerated set above.

mod commands;
mod config_write;
mod daemon;
mod tray;

use std::sync::Arc;

pub fn run() {
    let daemon_manager = Arc::new(daemon::DaemonManager::new());
    let dm = daemon_manager.clone();
    let dm_for_run = daemon_manager.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_deep_link::init())
        .manage(daemon_manager)
        .invoke_handler(tauri::generate_handler![
            commands::get_status,
            commands::set_tray_labels,
            commands::list_containers,
            commands::inspect_container,
            commands::container_stats,
            commands::all_container_stats,
            commands::gateway_get_landing,
            commands::gateway_set_landing,
            commands::stack_orca_yaml,
            commands::save_stack_orca_yaml,
            commands::stack_profiles,
            commands::mcp_clients,
            commands::mcp_connect,
            commands::mcp_disconnect,
            commands::mcp_command,
            commands::k8s_job_logs,
            commands::stack_compose_files,
            commands::save_stack_compose_file,
            commands::set_stack_profiles,
            commands::validate_orca_yaml,
            commands::start_container,
            commands::stop_container,
            commands::exec_container,
            commands::remove_container,
            commands::rename_container,
            commands::probe_container_ports,
            commands::gateway_route_states,
            commands::gateway_requests,
            commands::databases_api,
            commands::update_container,
            commands::export_docker_run,
            commands::export_compose,
            commands::container_list_files,
            commands::container_read_file,
            commands::commit_container,
            commands::create_and_run_container,
            commands::container_logs,
            commands::subscribe_container_logs,
            commands::unsubscribe_container_logs,
            commands::list_registries,
            commands::add_registry,
            commands::remove_registry,
            commands::search_images,
            commands::list_images,
            commands::pull_image,
            commands::pull_image_stream,
            commands::remove_image,
            commands::batch_delete_images,
            commands::prune_images,
            commands::tag_image,
            commands::build_image,
            commands::list_builds,
            commands::get_build,
            commands::get_build_logs,
            commands::delete_build,
            commands::get_build_stats,
            commands::build_from_url,
            commands::compare_builds,
            commands::list_build_targets,
            commands::start_build_target,
            commands::list_volumes,
            commands::remove_volume,
            commands::create_volume,
            commands::volume_list_files,
            commands::volume_read_file,
            commands::volume_containers,
            commands::volume_sizes,
            commands::inspect_image,
            commands::image_history,
            commands::image_list_files,
            commands::image_read_file,
            commands::import_image,
            commands::export_container_tar,
            commands::save_image_tar,
            commands::scan_image,
            commands::list_networks,
            commands::create_network,
            commands::remove_network,
            commands::network_topology,
            commands::list_stacks,
            commands::get_stack,
            commands::start_stack,
            commands::stop_stack,
            commands::restart_stack,
            commands::compose_up,
            commands::compose_deploy_path,
            commands::gateway_app_action,
            commands::validate_compose,
            commands::compose_down,
            commands::compose_pull,
            commands::update_stack_env,
            commands::subscribe_events,
            commands::get_machine_info,
            commands::k8s_status,
            commands::k8s_enable,
            commands::k8s_disable,
            commands::k8s_start,
            commands::k8s_reset,
            commands::k8s_get_runtime,
            commands::k8s_set_runtime,
            commands::k8s_namespaces,
            commands::k8s_pods,
            commands::k8s_deployments,
            commands::k8s_services,
            commands::k8s_ingresses,
            commands::k8s_pvcs,
            commands::k8s_pvs,
            commands::k8s_delete_pod,
            commands::k8s_delete_pvc,
            commands::k8s_scale_deployment,
            commands::k8s_restart_deployment,
            commands::k8s_pod_logs,
            commands::k8s_apply_yaml,
            commands::k8s_get_yaml,
            commands::k8s_events,
            commands::k8s_create_namespace,
            commands::k8s_delete_namespace,
            commands::k8s_configmaps,
            commands::k8s_secrets,
            commands::k8s_create_secret,
            commands::k8s_delete_secret,
            commands::k8s_update_secret,
            commands::k8s_create_pvc,
            commands::k8s_pod_metrics,
            commands::k8s_rollout_history,
            commands::k8s_rollout_undo,
            commands::k8s_daemonsets,
            commands::k8s_statefulsets,
            commands::k8s_replicasets,
            commands::k8s_scale_statefulset,
            commands::k8s_restart_statefulset,
            commands::k8s_delete_daemonset,
            commands::k8s_delete_statefulset,
            commands::k8s_delete_replicaset,
            commands::k8s_jobs,
            commands::k8s_cronjobs,
            commands::k8s_trigger_cronjob,
            commands::k8s_delete_job,
            commands::k8s_delete_cronjob,
            commands::k8s_suspend_cronjob,
            commands::k8s_hpas,
            commands::k8s_create_hpa,
            commands::k8s_delete_hpa,
            commands::k8s_network_policies,
            commands::k8s_delete_network_policy,
            commands::k8s_storage_classes,
            commands::k8s_crds,
            commands::k8s_helm_list,
            commands::k8s_helm_uninstall,
            commands::k8s_helm_available,
            commands::k8s_helm_install,
            commands::k8s_port_forward,
            commands::k8s_stop_port_forward,
            commands::k8s_list_port_forwards,
            commands::system_health,
            commands::host_uid,
            commands::env_status,
            commands::env_fix,
            commands::env_fix_stream,
            commands::engine_api,
            commands::list_templates,
            commands::refresh_templates,
            commands::deploy_template,
            commands::deploy_template_to_hosts,
            commands::save_user_template,
            commands::delete_user_template,
            commands::ai_ask,
            commands::get_intercept_docker_urls,
            commands::get_general_settings,
            commands::save_general_settings,
            commands::save_ai_settings,
            commands::get_ai_settings,
            commands::list_ai_models,
            commands::ai_local_servers,
            commands::start_daemon,
            commands::quit_port_holder,
            commands::daemon_version_mismatch,
            commands::vm_console,
            commands::vm_diagnosis,
            commands::save_diagnostics,
            commands::ask_ai_about_engine,
            commands::stop_daemon,
            commands::get_daemon_info,
            commands::check_for_updates,
            commands::get_api_token,
            commands::get_ca_certificate,
            commands::get_ca_info,
            commands::write_temp_file,
            commands::open_file_in_browser,
            commands::cleanup,
            commands::reconnect_runtime,
            commands::get_wsl_config,
            commands::save_wsl_config,
            commands::get_lima_settings,
            commands::save_lima_settings,
            commands::read_file,
            commands::save_compose_file,
            commands::get_stacks_dir,
            commands::check_ports,
            commands::list_remote_hosts,
            commands::add_remote_host,
            commands::update_remote_host,
            commands::remove_remote_host,
            commands::switch_host,
            commands::get_active_host,
            commands::test_remote_host,
            commands::probe_host,
            commands::probe_all_hosts,
            commands::compare_hosts,
            commands::list_deploy_rules,
            commands::save_deploy_rule,
            commands::delete_deploy_rule,
            commands::list_deploy_history,
            commands::test_deploy_webhook,
            commands::save_webhook_secret,
            commands::get_webhook_url,
            commands::get_daemon_ws_url,
            commands::get_daemon_base,
            commands::list_schedules,
            commands::save_schedule,
            commands::delete_schedule,
            commands::fetch_image_tags,
            commands::gateway_status,
            commands::gateway_start,
            commands::gateway_stop,
            commands::gateway_list_routes,
            commands::dev_api,
            commands::pick_folder,
            commands::inspect_folder,
            commands::workspace_api,
            commands::create_compose_in_folder,
            commands::set_folder_env,
            commands::folder_apps,
            commands::open_folder_in,
            commands::reveal_path,
            commands::gateway_add_route,
            commands::gateway_remove_route,
            commands::gateway_update_route,
            commands::gateway_check_ports,
            commands::gateway_get_config,
            commands::gateway_update_config,
            commands::gateway_get_links,
            commands::gateway_update_links,
            commands::gateway_dismiss_suggestion,
            commands::gateway_clear_dismissed,
            commands::gateway_get_dismissed,
            commands::gateway_traefik_status,
            commands::gateway_set_traefik_mode,
        ])
        .setup(move |app| {
            tray::setup_tray(app.handle())?;
            // AI tools run a copy of the orca command; bring it up to date.
            std::thread::spawn(commands::refresh_installed_cli);

            // macOS: native rounded corners
            #[cfg(target_os = "macos")]
            {
                use tauri::Manager;
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.with_webview(move |webview| {
                        use cocoa::appkit::{NSWindow, NSWindowStyleMask, NSWindowTitleVisibility};
                        use cocoa::base::{NO, YES, id};
                        unsafe {
                            let ns_window: id = webview.ns_window() as id;
                            // Re-add titled mask for native rounded corners + traffic light buttons
                            let mut mask = ns_window.styleMask();
                            mask |= NSWindowStyleMask::NSFullSizeContentViewWindowMask;
                            mask |= NSWindowStyleMask::NSTitledWindowMask;
                            mask |= NSWindowStyleMask::NSClosableWindowMask;
                            mask |= NSWindowStyleMask::NSMiniaturizableWindowMask;
                            mask |= NSWindowStyleMask::NSResizableWindowMask;
                            ns_window.setStyleMask_(mask);
                            // Hide the titlebar visually
                            ns_window.setTitlebarAppearsTransparent_(YES);
                            ns_window.setTitleVisibility_(NSWindowTitleVisibility::NSWindowTitleHidden);
                            ns_window.setHasShadow_(YES);
                            ns_window.setOpaque_(NO);
                        }
                    });
                }
            }

            dm.spawn_watchdog();

            // Auto-start daemon in background
            let dm_setup = dm.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = dm_setup.start().await {
                    tracing::warn!("Failed to auto-start daemon: {e}");
                }
            });

            // Check for updates in background
            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                use tauri_plugin_updater::UpdaterExt;
                match app_handle.updater() {
                    Ok(updater) => match updater.check().await {
                        Ok(Some(update)) => {
                            tracing::info!("Update available: v{}", update.version);
                        }
                        Ok(None) => {
                            tracing::debug!("No updates available");
                        }
                        Err(e) => {
                            tracing::debug!("Update check failed: {e}");
                        }
                    },
                    Err(e) => {
                        tracing::debug!("Updater not available: {e}");
                    }
                }
            });

            Ok(())
        })
        .on_window_event(|_window, _event| {
            // On macOS, hide the window instead of quitting when closed
            // (the app lives in the menu bar)
            #[cfg(target_os = "macos")]
            if let tauri::WindowEvent::CloseRequested { api, .. } = _event
                && _window.label() == "main"
            {
                use tauri::Emitter;
                api.prevent_close();
                let _ = _window.hide();
                // The GUI pauses its polling while nobody can see it.
                let _ = _window.emit("orca-window-visible", false);
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building orca")
        .run(move |_app, _event| {
            // Ensure the bundled daemon is killed when the app exits through
            // ANY path — tray "Quit Orca" (app.exit()), programmatic exit via
            // `tauri_plugin_process`, or the platform event loop terminating.
            // Without these handlers, `Drop for DaemonManager` only fires if
            // the `Arc` is dropped, which doesn't happen on `app.exit()` —
            // leaving the daemon orphaned on port 9477.
            match &_event {
                tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit => {
                    dm_for_run.stop();
                }
                _ => {}
            }

            #[cfg(target_os = "macos")]
            {
                use tauri::Manager;
                if let tauri::RunEvent::Reopen {
                    has_visible_windows, ..
                } = _event
                    && !has_visible_windows
                    && let Some(window) = _app.get_webview_window("main")
                {
                    use tauri::Emitter;
                    let _ = window.show();
                    let _ = window.set_focus();
                    let _ = window.emit("orca-window-visible", true);
                }
            }
        });
}
