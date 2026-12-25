//! Adds the icon and the version info to the Windows executable.

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::env;

    use winresource::{VersionInfo, WindowsResource};

    const ICON: &str = "assets/icon.ico";
    // Releases are numbered by the CI run that builds them.
    const BUILD_NUMBER: &str = "GITHUB_RUN_NUMBER";

    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed={ICON}");
    println!("cargo::rerun-if-env-changed={BUILD_NUMBER}");

    if env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return Ok(());
    }

    let major: u16 = env!("CARGO_PKG_VERSION_MAJOR").parse()?;
    let minor: u16 = env!("CARGO_PKG_VERSION_MINOR").parse()?;
    let patch: u16 = env!("CARGO_PKG_VERSION_PATCH").parse()?;
    let build: u16 = env::var(BUILD_NUMBER).map_or(Ok(0), |number| number.parse())?;
    let version = format!("{major}.{minor}.{patch}.{build}");
    let version_number = [major, minor, patch, build]
        .into_iter()
        .fold(0, |number, part| (number << 16_u32) | u64::from(part));

    WindowsResource::new()
        .set_language(0x0409) // English (United States)
        .set_icon(ICON)
        .set("CompanyName", "monosans")
        // Task Manager shows the description as the name of the app.
        .set("FileDescription", "Proxy scraper and checker")
        .set("InternalName", env!("CARGO_PKG_NAME"))
        .set("LegalCopyright", "Copyright (c) 2021 monosans")
        .set("OriginalFilename", concat!(env!("CARGO_PKG_NAME"), ".exe"))
        .set("FileVersion", &version)
        .set("ProductVersion", &version)
        .set_version_info(VersionInfo::FILEVERSION, version_number)
        .set_version_info(VersionInfo::PRODUCTVERSION, version_number)
        .compile()?;
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
}
