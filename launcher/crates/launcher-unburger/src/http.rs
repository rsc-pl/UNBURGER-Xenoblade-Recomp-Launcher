// SPDX-License-Identifier: GPL-3.0-or-later
//! Minimal HTTP boundary. The provider only talks to the official GitHub repository: the release
//! API and the `browser_download_url` of an asset returned by that API. No URL is fabricated.
//!
//! Tests never hit the network: they use [`HttpClient`] fakes. The production implementation uses
//! `ureq` with rustls, so no system OpenSSL is required.

use std::fs::File;
use std::io;
use std::path::Path;

pub const USER_AGENT: &str = "XC2-Native-Launcher/0.1 (UNBURGER provider)";

pub trait HttpClient {
    fn get_text(&self, url: &str) -> Result<String, String>;
    fn download(&self, url: &str, destination: &Path) -> Result<u64, String>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct UreqHttp;

impl HttpClient for UreqHttp {
    fn get_text(&self, url: &str) -> Result<String, String> {
        let mut response = ureq::get(url)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", USER_AGENT)
            .call()
            .map_err(|e| format!("GET {url} failed: {e}"))?;
        response
            .body_mut()
            .read_to_string()
            .map_err(|e| format!("reading {url} failed: {e}"))
    }

    fn download(&self, url: &str, destination: &Path) -> Result<u64, String> {
        let mut response = ureq::get(url)
            .header("Accept", "application/octet-stream")
            .header("User-Agent", USER_AGENT)
            .call()
            .map_err(|e| format!("GET {url} failed: {e}"))?;
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut file = File::create(destination).map_err(|e| e.to_string())?;
        io::copy(&mut response.body_mut().as_reader(), &mut file)
            .map_err(|e| format!("downloading {url} failed: {e}"))
    }
}
