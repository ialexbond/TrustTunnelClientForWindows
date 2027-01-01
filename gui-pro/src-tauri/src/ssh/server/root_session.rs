//! An SSH session for a piece of work of several root scripts. It outlives a connection that is
//! cut: the script whose answer got lost runs once more over a new one, so every script has to
//! stand a second run.

use super::root_script::{is_complete, wrap};
use super::server_camouflage::{as_root, is_connection_error};
use crate::ssh::{exec_command_quiet, quiet_sudo, SshHandler, SshParams};
use russh::client::Handle;
use std::time::Duration;
use tokio::sync::{MappedMutexGuard, Mutex, MutexGuard};

/// Far more than the slowest package mirror needs: a server that only keeps the app waiting must
/// not hold the work for good.
const LONGEST_SCRIPT: Duration = Duration::from_secs(20 * 60);

pub(super) struct RootSession {
    pub(super) app: tauri::AppHandle,
    pub(super) params: SshParams,
    pub(super) sudo: &'static str,
    handle: Mutex<Option<Handle<SshHandler>>>,
    codes: SessionCodes,
}

/// What a session answers when it cannot do its work. Whole codes: the interface logs only those it
/// finds in this source text.
#[derive(Clone, Copy)]
pub(super) struct SessionCodes {
    pub(super) no_root: &'static str,
    pub(super) connection_lost: &'static str,
}

impl RootSession {
    pub(super) async fn open(
        app: &tauri::AppHandle,
        params: SshParams,
        codes: SessionCodes,
    ) -> Result<Self, String> {
        let handle = params.connect_with_app(app.clone()).await?;
        let sudo = quiet_sudo(&handle).await;
        Ok(Self {
            app: app.clone(),
            params,
            sudo,
            handle: Mutex::new(Some(handle)),
            codes,
        })
    }

    /// The connection, dialled again when the last one is gone.
    pub(super) async fn connected(
        &self,
    ) -> Result<MappedMutexGuard<'_, Handle<SshHandler>>, String> {
        let mut slot = self.handle.lock().await;
        if slot.is_none() {
            tokio::time::sleep(Duration::from_secs(2)).await;
            *slot = Some(self.params.connect_with_app(self.app.clone()).await?);
        }
        MutexGuard::try_map(slot, Option::as_mut).map_err(|_| self.codes.connection_lost.into())
    }

    /// Somebody else is about to restart what this connection may run over.
    pub(super) async fn hang_up(&self) {
        *self.handle.lock().await = None;
    }

    pub(super) async fn run(&self, script: &str) -> Result<String, String> {
        let command = as_root(self.sudo, &wrap(script));
        for _ in 0..2 {
            let answer = {
                let handle = self.connected().await?;
                tokio::time::timeout(LONGEST_SCRIPT, exec_command_quiet(&handle, &command)).await
            };
            match answer {
                Ok(Ok((out, _))) if is_complete(&out) => return Ok(out),
                // A server that lets this user do nothing as root answers with nothing.
                Ok(Ok((out, code)))
                    if code > 0 && out.trim().is_empty() && !self.sudo.is_empty() =>
                {
                    return Err(self.codes.no_root.into());
                }
                Ok(Err(error)) if !is_connection_error(&error) => return Err(error),
                _ => self.hang_up().await,
            }
        }
        Err(self.codes.connection_lost.into())
    }
}
