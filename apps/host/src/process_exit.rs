use genet_native::process_exit::ProcessExit;
use wasmtime::component::Resource;

use crate::bindings::genehub::host::process_exit as wit;

impl wit::HostWatch for crate::load::Host {
    async fn exited(&mut self, watch: Resource<ProcessExit>) -> bool {
        self.table.get(&watch).is_ok_and(ProcessExit::exited)
    }

    async fn drop(&mut self, watch: Resource<ProcessExit>) -> wasmtime::Result<()> {
        self.table.delete(watch)?;
        Ok(())
    }
}

impl wit::Host for crate::load::Host {
    async fn observe(&mut self, pid: u32) -> Result<Resource<ProcessExit>, String> {
        let watch = ProcessExit::open(pid).map_err(|error| error.to_string())?;
        self.table.push(watch).map_err(|error| error.to_string())
    }
}
