use crate::catalog::GameEntry;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Write as _};
use std::path::Path;
use std::process::Command;
use zip::ZipArchive;

#[derive(Debug, Clone)]
pub enum InstallProgress {
    Downloading { downloaded: u64, total: Option<u64> },
    VerifyingHash,
    Extracting,
    RunningInstaller,
    Completed { executable: String },
    Failed(String),
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{:02x}", byte);
    }
    Ok(hex)
}

fn extract_zip(archive_path: &Path, dest_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dest_dir).map_err(|e| format!("Failed to create install dir: {}", e))?;
    let file = File::open(archive_path).map_err(|e| format!("Failed to open archive: {}", e))?;
    let mut archive =
        ZipArchive::new(file).map_err(|e| format!("Invalid zip archive: {}", e))?;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("Zip entry error: {}", e))?;

        let entry_name = entry
            .name()
            .map_err(|e| format!("Zip entry name error: {}", e))?
            .to_string();
        let mangled = entry
            .mangled_name()
            .map_err(|e| format!("Zip entry path error: {}", e))?;
        let out_path = dest_dir.join(mangled);

        if entry_name.ends_with('/') || entry_name.ends_with('\\') {
            fs::create_dir_all(&out_path)
                .map_err(|e| format!("Failed to create directory: {}", e))?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create parent directory: {}", e))?;
            }
            let mut outfile = File::create(&out_path)
                .map_err(|e| format!("Failed to create file {}: {}", out_path.display(), e))?;
            io::copy(&mut entry, &mut outfile)
                .map_err(|e| format!("Failed to extract {}: {}", out_path.display(), e))?;
        }
    }

    Ok(())
}

pub async fn install_entry<F>(entry: GameEntry, mut on_progress: F)
where
    F: FnMut(InstallProgress) + Send + 'static,
{
    let install_dir = Path::new(&entry.install_dir);
    if let Err(e) = fs::create_dir_all(install_dir) {
        on_progress(InstallProgress::Failed(format!(
            "Failed to create folder {}: {}",
            install_dir.display(),
            e
        )));
        return;
    }

    let archive_path = install_dir.join("download_package.bin");

    let resp = match reqwest::get(&entry.download_url).await {
        Ok(r) => r,
        Err(e) => {
            on_progress(InstallProgress::Failed(format!("Download request failed: {}", e)));
            return;
        }
    };

    if !resp.status().is_success() {
        on_progress(InstallProgress::Failed(format!(
            "HTTP error {}",
            resp.status()
        )));
        return;
    }

    let total = resp.content_length();
    let mut file = match File::create(&archive_path) {
        Ok(f) => f,
        Err(e) => {
            on_progress(InstallProgress::Failed(format!(
                "Failed to write file: {}",
                e
            )));
            return;
        }
    };

    let mut downloaded: u64 = 0;
    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                on_progress(InstallProgress::Failed(format!("Stream error: {}", e)));
                return;
            }
        };
        if let Err(e) = file.write_all(&chunk) {
            on_progress(InstallProgress::Failed(format!("Write error: {}", e)));
            return;
        }
        downloaded += chunk.len() as u64;
        on_progress(InstallProgress::Downloading { downloaded, total });
    }
    let _ = file.flush();
    drop(file);

    if !entry.sha256.trim().is_empty() {
        on_progress(InstallProgress::VerifyingHash);
        match sha256_file(&archive_path) {
            Ok(actual) => {
                if !actual.eq_ignore_ascii_case(entry.sha256.trim()) {
                    on_progress(InstallProgress::Failed(format!(
                        "SHA-256 mismatch (expected {}, got {})",
                        entry.sha256.trim(),
                        actual
                    )));
                    return;
                }
            }
            Err(e) => {
                on_progress(InstallProgress::Failed(format!("Hash check failed: {}", e)));
                return;
            }
        }
    }

    let is_zip = entry
        .download_url
        .to_lowercase()
        .contains(".zip")
        || ZipArchive::new(File::open(&archive_path).ok().unwrap_or_else(|| {
            File::open(&archive_path).expect("reopen archive")
        }))
        .is_ok();

    if is_zip {
        on_progress(InstallProgress::Extracting);
        if let Err(e) = extract_zip(&archive_path, install_dir) {
            on_progress(InstallProgress::Failed(e));
            return;
        }
    } else if entry.download_url.to_lowercase().ends_with(".exe") {
        on_progress(InstallProgress::RunningInstaller);
        let installer_exe = install_dir.join("setup_installer.exe");
        let _ = fs::copy(&archive_path, &installer_exe);
        if let Err(e) = Command::new(&installer_exe).status() {
            on_progress(InstallProgress::Failed(format!("Installer failed: {}", e)));
            return;
        }
    } else if !Path::new(&entry.executable).exists() {
        let target_exe = Path::new(&entry.executable);
        if let Some(parent) = target_exe.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::copy(&archive_path, target_exe);
    }

    let _ = fs::remove_file(&archive_path);
    on_progress(InstallProgress::Completed {
        executable: entry.executable,
    });
}