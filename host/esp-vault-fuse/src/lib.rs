pub mod fs;

use esp_vault_core::{VaultClient, VaultError};
use fs::EspVaultFs;
use fuser::{BackgroundSession, MountOption};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

pub struct MountedVault {
    mountpoint: PathBuf,
    _session: BackgroundSession,
}

impl MountedVault {
    pub fn mount(client: Arc<Mutex<VaultClient>>, mountpoint: PathBuf) -> Result<Self, VaultError> {
        // Heal stale unmounted FUSE endpoint if a previous process crashed with SIGKILL
        if mountpoint.metadata().is_err() {
            let _ = Command::new("fusermount3")
                .args(["-uz"])
                .arg(&mountpoint)
                .status();
        }
        if !mountpoint.exists() {
            std::fs::create_dir_all(&mountpoint)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&mountpoint, std::fs::Permissions::from_mode(0o700));
        }

        let filesystem = EspVaultFs::new(client)?;
        // Note: Do NOT pass MountOption::AutoUnmount because fusermount3 rejects it
        // unless 'user_allow_other' is enabled in /etc/fuse.conf.
        // BackgroundSession::drop cleanly unmounts via fusermount3 without root config.
        let options = vec![
            MountOption::FSName("esp-vault".to_string()),
            MountOption::Subtype("espvault".to_string()),
            MountOption::NoDev,
            MountOption::NoSuid,
        ];
        let session = fuser::spawn_mount2(filesystem, &mountpoint, &options)?;
        Ok(Self {
            mountpoint,
            _session: session,
        })
    }

    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    pub fn unmount(self) {
        // Dropping BackgroundSession cleanly unmounts the FUSE filesystem
        // and drops EspVaultFs (which zeroizes all decrypted RAM buffers).
        drop(self._session);
    }
}
