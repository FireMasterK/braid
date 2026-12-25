//! Keeping the screen awake while a phone drives the desktop.
//!
//! A presentation remote is useless if the screen blanks mid-slide, so the
//! presenter plugin holds an inhibitor for as long as a session is active. The
//! freedesktop screen saver interface is the portable way to ask: GNOME, KDE
//! and most other desktops implement it on the session bus.

use std::fmt::Debug;

use anyhow::{Context, Result};
use zbus::Connection;

/// The screen saver's well-known name and object.
const SCREENSAVER_NAME: &str = "org.freedesktop.ScreenSaver";
const SCREENSAVER_PATH: &str = "/org/freedesktop/ScreenSaver";
const SCREENSAVER_INTERFACE: &str = "org.freedesktop.ScreenSaver";

/// Where screensaver inhibition is requested.
#[async_trait::async_trait]
pub trait ScreensaverInhibitor: Send + Sync + Debug {
    /// Ask the desktop not to blank the screen.
    ///
    /// The returned cookie is what [`uninhibit`](Self::uninhibit) needs; a
    /// desktop that does not support inhibition returns `None` and the caller
    /// simply carries on.
    async fn inhibit(&self, reason: &str) -> Result<Option<u32>>;

    /// Release a previous inhibition.
    async fn uninhibit(&self, cookie: u32) -> Result<()>;
}

/// An inhibitor for desktops without a screen saver service.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullScreensaver;

#[async_trait::async_trait]
impl ScreensaverInhibitor for NullScreensaver {
    async fn inhibit(&self, _reason: &str) -> Result<Option<u32>> {
        Ok(None)
    }

    async fn uninhibit(&self, _cookie: u32) -> Result<()> {
        Ok(())
    }
}

/// The session bus's `org.freedesktop.ScreenSaver`.
#[derive(Debug)]
pub struct FreedesktopScreensaver {
    connection: Connection,
}

impl FreedesktopScreensaver {
    /// Connect to the session bus, or fall back to a no-op.
    pub async fn connect() -> std::sync::Arc<dyn ScreensaverInhibitor> {
        match Connection::session().await {
            Ok(connection) => std::sync::Arc::new(Self { connection }),
            Err(error) => {
                tracing::debug!(%error, "no session bus, screensaver inhibition is disabled");
                std::sync::Arc::new(NullScreensaver)
            }
        }
    }
}

#[async_trait::async_trait]
impl ScreensaverInhibitor for FreedesktopScreensaver {
    async fn inhibit(&self, reason: &str) -> Result<Option<u32>> {
        let reply = self
            .connection
            .call_method(
                Some(SCREENSAVER_NAME),
                SCREENSAVER_PATH,
                Some(SCREENSAVER_INTERFACE),
                "Inhibit",
                &("braid", reason),
            )
            .await
            .context("asking the screen saver to inhibit")?;
        let cookie: u32 = reply.body().deserialize().context("reading the inhibit cookie")?;
        Ok(Some(cookie))
    }

    async fn uninhibit(&self, cookie: u32) -> Result<()> {
        self.connection
            .call_method(
                Some(SCREENSAVER_NAME),
                SCREENSAVER_PATH,
                Some(SCREENSAVER_INTERFACE),
                "UnInhibit",
                &(cookie,),
            )
            .await
            .context("releasing the screen saver inhibition")?;
        Ok(())
    }
}

/// The session's screen saver, or a no-op when there is no session bus.
pub async fn screensaver_inhibitor() -> std::sync::Arc<dyn ScreensaverInhibitor> {
    FreedesktopScreensaver::connect().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_null_inhibitor_never_holds_a_cookie() {
        let inhibitor = NullScreensaver;
        assert_eq!(inhibitor.inhibit("testing").await.unwrap(), None);
        inhibitor.uninhibit(1).await.unwrap();
    }
}
