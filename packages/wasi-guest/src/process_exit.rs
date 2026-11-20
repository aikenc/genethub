use crate::wit::genehub::host::process_exit as wit;

pub struct ProcessExit(wit::Watch);

impl ProcessExit {
    pub fn open(pid: u32) -> std::io::Result<Self> {
        wit::observe(pid).map(Self).map_err(std::io::Error::other)
    }

    pub fn exited(&self) -> bool {
        self.0.exited()
    }
}
