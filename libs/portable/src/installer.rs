use super::{bin_reader::BinaryReader, install_args, resolve_within, APPNAME_RUNTIME_ENV_KEY};
use std::{
    fs,
    io::{self, Read, Write},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};
use windows::Win32::{
    Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_ProgramFiles, IsUserAnAdmin, SHGetKnownFolderPath, KF_FLAG_DEFAULT},
};

pub(super) fn authorized() -> bool {
    unsafe { IsUserAnAdmin().as_bool() }
}

// The portable cache belongs to the desktop user. An elevated installer must
// never execute code from that cache or copy its contents into Program Files.
fn create_staging_directory() -> io::Result<PathBuf> {
    let value = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None) }
        .map_err(io::Error::other)?;
    let path = unsafe { value.to_string() };
    unsafe { CoTaskMemFree(Some(value.0.cast())) };
    let root = PathBuf::from(path.map_err(io::Error::other)?);
    for parent in root.ancestors() {
        let metadata = fs::symlink_metadata(parent)?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(io::Error::other("Invalid Program Files directory"));
        }
    }
    let dir = root.join(format!("tcdesk-setup-{}", std::process::id()));
    fs::create_dir(&dir)?;
    Ok(dir)
}

fn extract_and_run(reader: BinaryReader, args: &[String], dir: &Path) -> io::Result<i32> {
    let resolve = |name: &str| {
        resolve_within(dir, name).ok_or_else(|| io::Error::other("Invalid installer package path"))
    };
    let exe = resolve(&reader.exe)?;
    for file in reader.files {
        let path = resolve(&file.path)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut bytes = Vec::new();
        brotli::Decompressor::new(file.raw, 4096).read_to_end(&mut bytes)?;
        if format!("{:x}", md5::compute(&bytes)).as_bytes() != file.md5_code {
            return Err(io::Error::other("Damaged installer payload"));
        }
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)?
            .write_all(&bytes)?;
    }
    let wrapper = std::env::current_exe()?;
    let name = wrapper
        .file_name()
        .ok_or_else(|| io::Error::other("Missing installer name"))?;
    let status = Command::new(exe)
        .current_dir(dir)
        .env(APPNAME_RUNTIME_ENV_KEY, name)
        .env_remove(install_args::IMPLICIT_SETUP)
        .args(args)
        .status()?;
    Ok(status.code().unwrap_or(1))
}

pub(super) fn run(reader: BinaryReader, args: &[String]) -> io::Result<i32> {
    let dir = create_staging_directory()?;
    let result = extract_and_run(reader, args, &dir);
    if let Err(err) = fs::remove_dir_all(&dir) {
        eprintln!(
            "Failed to remove installer staging directory {}: {err}",
            dir.display()
        );
    }
    result
}
