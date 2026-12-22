use super::{
    get_install_info, get_msi_product_code, get_msi_uninstall_subkey, get_silent_install_options,
    get_subkey, install_me, installer_shell, is_self_service_running, is_win_10_or_greater,
    update_me, win_topmost_window, HKLM_PREFIX, REG_NAME_INSTALL_PRINTER,
    REG_NAME_WINDOWS_INSTALLER,
};
use crate::{common::fork_update::stable_version, update_hash::sha256_reader_hex};
use hbb_common::{
    anyhow::{anyhow, ensure, Context, Error},
    config,
    sysinfo::System,
    ResultType,
};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
use windows::Win32::{
    Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_DELETE_ON_CLOSE},
    UI::Shell::FOLDERID_ProgramFiles,
};
use winreg::{enums::*, RegKey};

fn check_registry_views(machine: &RegKey, path: &str, msi: bool) -> ResultType<bool> {
    let name = crate::get_app_name();
    let mut found = false;
    for key in [
        format!("Software\\{name}\\InstallState\\{name}"),
        get_subkey(&name, false)
            .trim_start_matches(HKLM_PREFIX)
            .to_owned(),
    ] {
        for view in [KEY_WOW64_32KEY, KEY_WOW64_64KEY] {
            let record = match machine.open_subkey_with_flags(&key, KEY_READ | view) {
                Ok(record) => record,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let location: String = record.get_value("InstallLocation")?;
            found = true;
            ensure!(
                location.trim_end_matches('\\').eq_ignore_ascii_case(path)
                    && record.get_value::<u32, _>(REG_NAME_WINDOWS_INSTALLER)? == u32::from(msi),
                "Conflicting Windows installer registration"
            );
        }
    }
    Ok(found)
}

fn check_machine(exe: &str) -> ResultType<()> {
    let mut file = File::open(exe)?;
    let mut header = [0; 64];
    file.read_exact(&mut header)?;
    ensure!(&header[..2] == b"MZ", "Invalid installed executable");
    let offset = u32::from_le_bytes(header[60..].try_into()?);
    file.seek(SeekFrom::Start(u64::from(offset)))?;
    let mut pe = [0; 6];
    file.read_exact(&mut pe)?;
    let machine = u16::from_le_bytes([pe[4], pe[5]]);
    ensure!(
        &pe[..4] == b"PE\0\0"
            && matches!(
                (std::env::consts::ARCH, machine),
                ("x86", 0x014c) | ("x86_64", 0x8664) | ("aarch64", 0xaa64)
            ),
        "Installed application architecture mismatch"
    );
    Ok(())
}

pub(crate) fn registered_install_version(msi: bool) -> ResultType<Option<[u16; 3]>> {
    let (subkey, path, _, exe) = get_install_info();
    let machine = RegKey::predef(HKEY_LOCAL_MACHINE);
    let registered = check_registry_views(&machine, &path, msi)?;
    let open = |name: &str| machine.open_subkey(name.strip_prefix(HKLM_PREFIX).unwrap_or(name));
    let key = match open(&subkey) {
        Ok(key) => key,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            ensure!(
                !registered && !Path::new(&exe).try_exists()?,
                "Missing installer registration"
            );
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(
        key.get_value::<u32, _>(REG_NAME_WINDOWS_INSTALLER)? == u32::from(msi),
        "Installer family mismatch"
    );
    let location: String = key.get_value("InstallLocation")?;
    ensure!(
        !location.is_empty() && Path::new(&path).is_absolute(),
        "Invalid installation path"
    );
    if crate::get_app_name() == config::DEFAULT_APP_NAME {
        installer_shell::validate_tcdesk_install_path(&path)?;
    }
    let metadata = fs::symlink_metadata(&exe)?;
    ensure!(
        metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
        "Invalid installed executable"
    );
    check_machine(&exe)?;
    let other_runtime = if cfg!(feature = "flutter") {
        "sciter.dll"
    } else {
        "flutter_windows.dll"
    };
    ensure!(
        !Path::new(&path).join(other_runtime).try_exists()?,
        "Application UI mismatch"
    );
    let display = if msi {
        let product = get_msi_product_code(&subkey, Some(true))?.context("Missing MSI product")?;
        open(&get_msi_uninstall_subkey(&product)?)?
    } else {
        key
    };
    ensure!(
        display
            .get_value::<String, _>("DisplayName")?
            .eq_ignore_ascii_case(&crate::get_app_name()),
        "Installed product mismatch"
    );
    let version: String = display.get_value("DisplayVersion")?;
    // The MSI adds a fourth, numeric package revision to the release version.
    let release = if msi && version.matches('.').count() == 3 {
        let (release, revision) = version.rsplit_once('.').context("Missing MSI revision")?;
        revision.parse::<u32>()?;
        release
    } else {
        &version
    };
    Ok(Some(
        stable_version(release).context("Invalid installed version")?,
    ))
}

pub(super) fn copy_payload(source: &str, path: &str, restore: &str) -> ResultType<String> {
    installer_shell::validate_install_value(source)?;
    installer_shell::validate_install_value(path)?;
    let parent = Path::new(source)
        .parent()
        .context("Missing package directory")?;
    let failure = if restore.is_empty() {
        "exit /b 1".to_owned()
    } else {
        format!("({restore} & exit /b 1)")
    };
    Ok(format!(
        "XCOPY \"{}\" \"{path}\" /Y /E /H /I /K /R /Z || {failure}\r\n\
         if exist \"{broker}\" copy /Y \"{broker}\" \"{path}\\{}\"",
        parent.display(),
        win_topmost_window::INJECTED_PROCESS_EXE,
        broker = win_topmost_window::ORIGIN_PROCESS_EXE,
    ))
}

fn installed_files_match(compare: bool) -> ResultType<bool> {
    let (_, installed, _, _) = get_install_info();
    for parent in Path::new(&installed).ancestors() {
        match fs::symlink_metadata(parent) {
            Ok(metadata) => ensure!(
                metadata.is_dir()
                    && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
                "Invalid installation directory"
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let source = std::env::current_exe()?;
    let source = source.parent().context("Missing package directory")?;
    #[cfg(feature = "flutter")]
    {
        for name in [
            "librustdesk.dll",
            "flutter_windows.dll",
            "data/icudtl.dat",
            "data/app.so",
        ] {
            ensure!(source.join(name).is_file(), "Missing installer file {name}");
        }
        ensure!(
            source.join("data/flutter_assets").is_dir(),
            "Missing Flutter assets"
        );
    }
    #[cfg(not(feature = "flutter"))]
    ensure!(
        source.join("sciter.dll").is_file(),
        "Missing Sciter runtime"
    );
    let mut matched = compare;
    let mut directories = vec![(source.to_path_buf(), Path::new(&installed).to_path_buf())];
    while let Some((from, to)) = directories.pop() {
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let dest = to.join(entry.file_name());
            let src = fs::symlink_metadata(entry.path())?;
            let dst = match fs::symlink_metadata(&dest) {
                Ok(metadata) => Some(metadata),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            ensure!(
                src.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
                    && !dst
                        .as_ref()
                        .is_some_and(|d| d.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0),
                "Invalid installer payload link"
            );
            if src.is_dir() {
                directories.push((entry.path(), dest));
            } else if matched {
                matched = dst.is_some_and(|d| d.is_file() && src.len() == d.len())
                    && sha256_reader_hex(&mut File::open(entry.path())?)?
                        == sha256_reader_hex(&mut File::open(&dest)?)?;
            }
        }
    }
    Ok(matched)
}

fn require_stopped() -> ResultType<()> {
    let mut system = System::new();
    system.refresh_processes();
    let current = (std::process::id() as usize).into();
    let name = format!("{}.exe", crate::get_app_name());
    ensure!(
        system.process(current).is_some()
            && !is_self_service_running()
            && !system.processes().values().any(|process| {
                process.pid() != current && process.name().eq_ignore_ascii_case(&name)
            }),
        "Stop the service and close all application windows and sessions before upgrading"
    );
    Ok(())
}

fn set_printer(enabled: bool) -> ResultType<()> {
    let name = crate::get_app_name();
    if remote_printer::is_rd_printer_installed(&name)? != enabled {
        if enabled {
            remote_printer::install_update_printer(&name)?;
        } else {
            remote_printer::uninstall_printer(&name);
        }
        ensure!(
            remote_printer::is_rd_printer_installed(&name)? == enabled,
            "Printer setup failed"
        );
    }
    let key = RegKey::predef(HKEY_CLASSES_ROOT)
        .open_subkey_with_flags(format!(".{}", name.to_lowercase()), KEY_SET_VALUE)?;
    key.set_value(REG_NAME_INSTALL_PRINTER, &if enabled { "1" } else { "0" })?;
    Ok(())
}

pub(crate) fn run_silent_install(
    printer: Option<bool>,
    debug: bool,
    update: bool,
) -> Result<(), (i32, Error)> {
    let root = installer_shell::get_known_folder(&FOLDERID_ProgramFiles).map_err(|e| (1, e))?;
    let _lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
        .open(root.join("tcdesk-install.lock"))
        .map_err(|e| {
            (
                if e.kind() == io::ErrorKind::AlreadyExists {
                    6
                } else {
                    1
                },
                e.into(),
            )
        })?;
    if crate::managed_policy::installation_disabled() {
        return Err((3, anyhow!("Installation disabled by policy")));
    }
    let version =
        stable_version(crate::VERSION).ok_or_else(|| (5, anyhow!("Invalid package version")))?;
    let installed = registered_install_version(false).map_err(|e| (5, e))?;
    if (update && installed.is_none()) || installed.is_some_and(|old| old > version) {
        return Err((5, anyhow!("Incompatible installation or downgrade")));
    }
    let current = installed_files_match(installed == Some(version)).map_err(|e| (5, e))?;
    if current && printer.is_none() {
        return Ok(());
    }
    let was_running = is_self_service_running();
    if installed.is_some() && !update {
        require_stopped().map_err(|e| (6, e))?;
    }
    let result = (|| -> ResultType<()> {
        if installed.is_none() {
            install_me(
                get_silent_install_options(printer),
                String::new(),
                true,
                debug,
            )?;
        } else if !current {
            update_me(debug)?;
        }
        ensure!(
            registered_install_version(false)? == Some(version),
            "Installed version mismatch"
        );
        ensure!(
            installed_files_match(true)?,
            "Installed files differ from package"
        );
        let start_service = installed.is_none()
            && !config::is_outgoing_only()
            && config::Config::get_option("stop-service") != "Y";
        if was_running || start_service {
            ensure!(is_self_service_running(), "Service failed to restart");
        }
        if let Some(enabled) = printer.filter(|_| is_win_10_or_greater()) {
            set_printer(enabled)?;
        }
        Ok(())
    })();
    result.map_err(|e| (1, e))
}
