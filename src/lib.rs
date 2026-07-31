// SPDX-License-Identifier: MPL-2.0

//! Safe, capability-aware display configuration for the COSMIC desktop.

pub mod app;
pub mod applet;
mod arrangement;
pub mod automation;
pub mod backend;
pub mod domain;
mod hardware;
pub mod i18n;
mod identification;
pub mod integration;
pub mod persistence;
pub mod profile;
pub mod service;
pub mod test_support;

pub const APP_ID: &str = "io.github.kotoha25.CosmicDisplayControl";
pub const APPLET_ID: &str = "io.github.kotoha25.CosmicDisplayControlApplet";
