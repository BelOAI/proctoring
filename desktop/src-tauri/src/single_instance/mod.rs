// Copyright 2019-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: MIT
//! Adapted from tauri-plugin-single-instance 2.5.5 (MIT, see LICENSE_MIT).
//! https://github.com/tauri-apps/plugins-workspace/tree/128190689dbe59b59d344e01bf07b00862aa3791/plugins/single-instance/src
//!
//! Cargo resolves its zbus 5 dependency even on non-Linux targets. Until the
//! upstream plugin migrates, compare windows.rs and macos.rs with each upstream
//! security update. These retain the original wire formats, without the optional
//! semver suffix. Linux uses the same D-Bus contract through libdbus. Switch
//! back to the upstream plugin with deep-link enabled once its graph is clean.

use tauri::{plugin::TauriPlugin, AppHandle, Manager, Resource, Runtime};

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;
#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod platform;

type SingleInstanceCallback<R> =
    dyn FnMut(&AppHandle<R>, Vec<String>, String) + Send + Sync + 'static;

pub(super) fn init<R: Runtime>() -> TauriPlugin<R> {
    platform::init(Box::new(|app, args, _cwd| {
        if let Some(deep_link) = app.try_state::<tauri_plugin_deep_link::DeepLink<R>>() {
            deep_link.handle_cli_arguments(args.iter());
        }
    }))
}

// Tauri clears the resource table on exit and before a restart.
fn manage_instance_lock<R: Runtime>(app: &AppHandle<R>, lock: impl Resource) {
    app.resources_table().add(lock);
}
