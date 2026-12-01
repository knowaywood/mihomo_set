use anyhow::{Result, bail};

#[cfg(not(unix))]
pub(crate) fn mset() -> Result<()> {
    bail!("self-update supports Linux and macOS only")
}

#[cfg(unix)]
pub(crate) use unix::{core, mset};

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::{
        install,
        release::{MAX_BINARY_SIZE, MSET_REPO, Release, read_limited},
    };
    use anyhow::Context;
    use std::{
        fs::{self, DirBuilder, File, OpenOptions, Permissions},
        io::Write,
        os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, fchown},
        path::{Path, PathBuf},
        process::{Command, Stdio},
        time::{SystemTime, UNIX_EPOCH},
    };

    pub(crate) fn core(dir: &Path, tag: Option<&str>) -> Result<()> {
        let target = install::core_platform()?;
        let path = dir.join("mihomo");
        let metadata = path
            .symlink_metadata()
            .with_context(|| format!("cannot find {}; run mset setup first", path.display()))?;
        if !metadata.is_file() {
            bail!("{} must be a regular file", path.display());
        }
        let original = File::open(&path)?;
        let (tag, bytes) = install::download_core(target, tag)?;
        if metadata.len() == bytes.len() as u64 && fs::read(&path)? == bytes {
            println!("Mihomo {tag} is already installed in {}.", dir.display());
            return Ok(());
        }

        let staging = Staging::new(dir)?;
        staging.replace(&path, &original, &bytes, true)?;
        println!("Updated Mihomo to {tag} in {}.", dir.display());
        println!("To apply it to a running mset-managed instance, run mset restart --dir {dir:?}");
        Ok(())
    }

    pub(crate) fn mset() -> Result<()> {
        let platform = match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") => "linux-x86_64",
            ("linux", "aarch64") => "linux-arm64",
            ("macos", "x86_64") => "macos-x86_64",
            ("macos", "aarch64") => "macos-arm64",
            (os, arch) => bail!("self-update does not support {os}/{arch}"),
        };
        let path = std::env::current_exe()?.canonicalize()?;
        let original = File::open(&path)?;
        original
            .try_lock()
            .context("cannot lock mset for self-update")?;

        let current = env!("CARGO_PKG_VERSION");
        println!("Looking up the latest stable mset release for {platform}...");
        let release = Release::fetch(MSET_REPO, None)?;
        let tag = release.tag()?;
        if !is_newer(tag, current)? {
            println!("mset {current} is up to date (latest stable release: {tag}).");
            return Ok(());
        }

        let parent = path
            .parent()
            .context("mset executable has no parent directory")?;
        let staging = Staging::new(parent)?;
        let package = format!("mset-{tag}-{platform}");
        let archive = release.download(&format!("{package}.tar.gz"), true)?;
        let binary = staging.extract_mset(&package, &archive)?;
        staging.replace(&path, &original, &binary, false)?;
        println!(
            "Updated mset from {current} to {tag} at {}.",
            path.display()
        );
        Ok(())
    }

    fn is_newer(tag: &str, current: &str) -> Result<bool> {
        fn version_tuple(version: &str) -> Result<(u64, u64, u64)> {
            let mut parts = version.split('.');
            let major = parts.next().context("missing major version")?.parse()?;
            let minor = parts.next().context("missing minor version")?.parse()?;
            let patch = parts.next().context("missing patch version")?.parse()?;
            if parts.next().is_some() {
                bail!("invalid version {version:?}");
            }
            Ok((major, minor, patch))
        }

        let latest = tag
            .strip_prefix('v')
            .context("expected a stable v-prefixed mset release tag")?;
        let installed = current.split(['-', '+']).next().unwrap_or(current);
        let latest = version_tuple(latest).context("invalid stable mset release tag")?;
        let installed = version_tuple(installed)?;
        let prerelease = current.split('+').next().is_some_and(|v| v.contains('-'));
        Ok(latest > installed || (latest == installed && prerelease))
    }

    struct Staging(PathBuf);

    impl Staging {
        fn new(parent: &Path) -> Result<Self> {
            let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
            let path = parent.join(format!(".mset-update-{}-{timestamp}", std::process::id()));
            DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .with_context(|| {
                    format!(
                        "cannot stage update in {}; check directory permissions",
                        parent.display()
                    )
                })?;
            Ok(Self(path))
        }

        fn extract_mset(&self, package: &str, archive: &[u8]) -> Result<Vec<u8>> {
            let archive_path = self.0.join("release.tar.gz");
            fs::write(&archive_path, archive)?;
            // Stream only the expected member. tar never writes archive paths to disk.
            let mut tar = Command::new("tar")
                .arg("-xOzf")
                .arg(&archive_path)
                .arg(format!("{package}/mset"))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .context("cannot run tar to extract the mset release")?;
            let result = read_limited(
                tar.stdout.take().context("cannot read tar output")?,
                MAX_BINARY_SIZE,
            );
            if result.is_err() {
                let _ = tar.kill();
            }
            let status = tar.wait()?;
            let bytes = result.context("cannot extract mset from release archive")?;
            if !status.success() {
                bail!("tar failed to extract mset ({status})");
            }
            Ok(bytes)
        }

        fn replace(
            &self,
            destination: &Path,
            original: &File,
            bytes: &[u8],
            preserve_caps: bool,
        ) -> Result<()> {
            let path = self.0.join("binary");
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            file.write_all(bytes)?;
            let metadata = original.metadata()?;
            let staged = file.metadata()?;
            if (staged.uid(), staged.gid()) != (metadata.uid(), metadata.gid()) {
                fchown(&file, Some(metadata.uid()), Some(metadata.gid()))
                    .context("cannot preserve executable ownership")?;
            }
            file.set_permissions(Permissions::from_mode(metadata.mode() & 0o777))?;
            #[cfg(target_os = "linux")]
            if preserve_caps {
                preserve_linux_capabilities(original, &file)?;
            }
            #[cfg(not(target_os = "linux"))]
            let _ = preserve_caps;
            file.sync_all()?;

            let current = destination.symlink_metadata()?;
            if (current.dev(), current.ino()) != (metadata.dev(), metadata.ino()) {
                bail!(
                    "{} changed while updating; retry the command",
                    destination.display()
                );
            }
            fs::rename(&path, destination)
                .with_context(|| format!("cannot replace {}", destination.display()))?;
            Ok(())
        }
    }

    impl Drop for Staging {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(target_os = "linux")]
    fn preserve_linux_capabilities(original: &File, replacement: &File) -> Result<()> {
        use std::{io, os::fd::AsRawFd};

        let name = c"security.capability";
        let mut bytes = [0u8; 64];
        // The descriptors identify the original and staged inodes even across a rename.
        let size = unsafe {
            libc::fgetxattr(
                original.as_raw_fd(),
                name.as_ptr(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
            )
        };
        if size < 0 {
            let error = io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP)) {
                return Ok(());
            }
            return Err(error).context("cannot read the existing Mihomo file capabilities");
        }
        let result = unsafe {
            libc::fsetxattr(
                replacement.as_raw_fd(),
                name.as_ptr(),
                bytes.as_ptr().cast(),
                size as usize,
                0,
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error()).context(
                "cannot preserve Mihomo TUN capabilities; retry with sudo and the original --dir",
            );
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn self_update_only_accepts_newer_stable_versions() {
            assert!(is_newer("v0.1.10", "0.1.9").unwrap());
            assert!(is_newer("v0.1.1", "0.1.1-beta.1+build").unwrap());
            assert!(!is_newer("v0.1.1", "0.1.1+build").unwrap());
            assert!(!is_newer("v0.1.1", "0.2.0").unwrap());
            assert!(is_newer("v0.1.2-rc.1", "0.1.1").is_err());
        }

        #[test]
        fn replacement_preserves_mode_and_refuses_a_changed_destination() {
            let root = Staging::new(&std::env::temp_dir()).unwrap();
            let path = root.0.join("mset");
            fs::write(&path, b"old binary").unwrap();
            fs::set_permissions(&path, Permissions::from_mode(0o751)).unwrap();
            let original = File::open(&path).unwrap();
            Staging::new(&root.0)
                .unwrap()
                .replace(&path, &original, b"new binary", true)
                .unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"new binary");
            assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o751);

            assert!(
                Staging::new(&root.0)
                    .unwrap()
                    .replace(&path, &original, b"stale binary", false)
                    .is_err()
            );
            assert_eq!(fs::read(&path).unwrap(), b"new binary");
        }

        #[test]
        fn self_update_extracts_the_executable_from_the_release_layout() {
            let root = Staging::new(&std::env::temp_dir()).unwrap();
            let package = "mset-v1.2.3-linux-x86_64";
            let contents = root.0.join(package);
            fs::create_dir(&contents).unwrap();
            fs::write(contents.join("mset"), b"release binary").unwrap();
            fs::write(contents.join("README.md"), b"release documentation").unwrap();
            let archive = Command::new("tar")
                .current_dir(&root.0)
                .args(["-czf", "-", package])
                .output()
                .unwrap();
            assert!(archive.status.success());
            assert_eq!(
                root.extract_mset(package, &archive.stdout).unwrap(),
                b"release binary"
            );
        }
    }
}
