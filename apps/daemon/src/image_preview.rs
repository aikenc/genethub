//! Image resize dispatch. Native tests use their blocking pool; production
//! WASM delegates CPU work to the shell and polls without parking the guest.

use std::time::Duration;

#[cfg(not(target_family = "wasm"))]
pub use genet_native::image_preview::ImageResult;
#[cfg(target_family = "wasm")]
pub use genet_wasi::image_preview::ImageResult;

pub async fn resize(bytes: Vec<u8>, edge: u16) -> Result<ImageResult, String> {
    #[cfg(target_family = "wasm")]
    {
        genet_wasi::image_preview::resize(bytes, edge, Duration::from_secs(15)).await
    }
    #[cfg(not(target_family = "wasm"))]
    {
        let task = crate::blocking::run(move || {
            if !matches!(edge, 128 | 1024) {
                return Err("image input exceeds the preview budget".into());
            }
            genet_native::image_preview::resize(&bytes, edge)
        });
        tokio::time::timeout(Duration::from_secs(15), task)
            .await
            .map_err(|_| "image preview timed out".to_string())?
            .map_err(|error| error.to_string())?
    }
}
