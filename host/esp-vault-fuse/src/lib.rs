pub mod fs;

use esp_vault_core::{VaultClient, VaultError};
use fs::{EspVaultFs, UnlockCallback, VaultFsControl};
use fuser::{BackgroundSession, MountOption};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

pub use fs::VaultFsControl as FsControl;

pub struct MountedVault {
    mountpoint: PathBuf,
    control: Arc<VaultFsControl>,
    _session: BackgroundSession,
}

impl MountedVault {
    pub fn mount(
        client: Arc<Mutex<VaultClient>>,
        mountpoint: PathBuf,
        volume_id: Option<String>,
    ) -> Result<Self, VaultError> {
        let control = Arc::new(VaultFsControl::new(true));
        Self::mount_with_control(client, mountpoint, volume_id, control, None)
    }

    pub fn mount_with_control(
        client: Arc<Mutex<VaultClient>>,
        mountpoint: PathBuf,
        volume_id: Option<String>,
        control: Arc<VaultFsControl>,
        on_locked_access: Option<UnlockCallback>,
    ) -> Result<Self, VaultError> {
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

        let fs_name = match volume_id.as_deref().filter(|s| !s.is_empty()) {
            Some(vid) => format!("esp-vault-{}", &vid[..vid.len().min(8)]),
            None => "esp-vault".to_string(),
        };
        let filesystem =
            EspVaultFs::new(client, volume_id, Arc::clone(&control), on_locked_access)?;
        let options = vec![
            MountOption::FSName(fs_name),
            MountOption::Subtype("espvault".to_string()),
            MountOption::NoDev,
            MountOption::NoSuid,
        ];
        let session = fuser::spawn_mount2(filesystem, &mountpoint, &options)?;
        Ok(Self {
            mountpoint,
            control,
            _session: session,
        })
    }

    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    pub fn control(&self) -> &Arc<VaultFsControl> {
        &self.control
    }

    pub fn mark_unlocked(&self) {
        self.control.set_unlocked();
    }

    pub fn mark_locked(&self) {
        self.control.set_locked();
    }

    pub fn unmount(self) {
        self.control.set_locked();
        drop(self._session);
    }
}
