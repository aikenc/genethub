//! Native filesystem notifications. Recursive registration runs off the guest.
use genet_native::fs_watch::Watch;
use tokio::task::JoinHandle;
use wasmtime::component::Resource;

use crate::bindings::genehub::host::fs_watch as wit;

pub enum GuestWatch {
    Pending(JoinHandle<anyhow::Result<Watch>>),
    Ready(Watch),
    Failed,
}

impl wit::HostWatch for crate::load::Host {
    async fn changed(&mut self, watch: Resource<GuestWatch>) -> u8 {
        let Ok(watch) = self.table.get_mut(&watch) else {
            return 0;
        };
        match watch {
            GuestWatch::Pending(job) if job.is_finished() => match job.await {
                Ok(Ok(ready)) => {
                    *watch = GuestWatch::Ready(ready);
                    1 // Also covers edits made while the native watch was installing.
                }
                _ => {
                    *watch = GuestWatch::Failed;
                    3
                }
            },
            GuestWatch::Ready(watch) => watch.take(),
            GuestWatch::Pending(_) | GuestWatch::Failed => 0,
        }
    }

    async fn drop(&mut self, watch: Resource<GuestWatch>) -> wasmtime::Result<()> {
        self.table.delete(watch)?;
        Ok(())
    }
}

impl wit::Host for crate::load::Host {
    async fn shallow_generation(&mut self) -> u64 {
        genet_native::fs_watch::shallow_generation()
    }

    async fn observe(
        &mut self,
        path: String,
        recursive: bool,
    ) -> Result<Resource<GuestWatch>, String> {
        let path = crate::guest_paths::host_path_from_guest(&path);
        let watch = if recursive {
            GuestWatch::Pending(tokio::task::spawn_blocking(move || {
                Watch::open(&path, true)
            }))
        } else {
            GuestWatch::Ready(Watch::open(&path, false).map_err(|error| error.to_string())?)
        };
        self.table.push(watch).map_err(|error| error.to_string())
    }
}
