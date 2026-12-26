pub struct VcpuSwitchData;
impl VcpuSwitchData {
    pub fn save() -> Self {
        Self
    }

    pub fn restore(&self) {}
}

pub struct HypervisorSwitchData;
impl HypervisorSwitchData {
    pub fn save() -> Self {
        Self
    }

    pub fn restore(&self) {}
}
