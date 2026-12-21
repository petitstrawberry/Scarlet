use core::arch::asm;

pub const ICH_LR_STATE_INVALID: u64 = 0b00 << 62;
pub const ICH_LR_STATE_PENDING: u64 = 0b01 << 62;
pub const ICH_LR_STATE_ACTIVE: u64 = 0b10 << 62;
pub const ICH_LR_STATE_PENDING_ACTIVE: u64 = 0b11 << 62;
pub const ICH_LR_HW: u64 = 1 << 61;
pub const ICH_LR_GROUP: u64 = 1 << 60;
pub const ICH_LR_PRIORITY_SHIFT: u32 = 48;
pub const ICH_LR_VINTID_MASK: u64 = (1 << 32) - 1;
pub const ICH_LR_EOI: u64 = 1 << 41;

pub const ICH_HCR_EN: u64 = 1 << 0;
pub const ICH_HCR_UIE: u64 = 1 << 1;
pub const ICH_HCR_LRENPIE: u64 = 1 << 2;
pub const ICH_HCR_NPIE: u64 = 1 << 3;
pub const ICH_HCR_VGRP0EIE: u64 = 1 << 4;
pub const ICH_HCR_VGRP1EIE: u64 = 1 << 6;
pub const ICH_HCR_TDIR: u64 = 1 << 14;

pub const ICH_VMCR_VENG0: u64 = 1 << 0;
pub const ICH_VMCR_VENG1: u64 = 1 << 1;
pub const ICH_VMCR_VFIQEN: u64 = 1 << 3;
pub const ICH_VMCR_VEOIM: u64 = 1 << 9;
pub const ICH_VMCR_VBPR1_SHIFT: u32 = 18;
pub const ICH_VMCR_VBPR0_SHIFT: u32 = 21;
pub const ICH_VMCR_VPMR_SHIFT: u32 = 24;

pub struct VgicState {
    pub num_lrs: usize,
    pub hcr: u64,
    pub vmcr: u64,
    pub lr_shadow: [u64; 16],
    pub resample_generation: [u64; 16],
}

impl VgicState {
    pub fn new(num_lrs: usize) -> Self {
        Self {
            num_lrs,
            // Start with initialized control state so the first entry restores
            // pending shadow LRs instead of clearing them during hardware init.
            hcr: guest_hcr(),
            vmcr: guest_vmcr(),
            lr_shadow: [0; 16],
            resample_generation: [0; 16],
        }
    }
}

#[inline(always)]
unsafe fn read_ich_vtr_el2() -> u64 {
    let val: u64;
    // SAFETY: caller guarantees execution at EL2 where ICH_VTR_EL2 is accessible.
    unsafe {
        asm!("mrs {}, ich_vtr_el2", out(reg) val, options(nostack));
    }
    val
}

#[inline(always)]
unsafe fn read_ich_lr(index: usize) -> u64 {
    match index {
        0 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr0_el2", out(reg) val, options(nostack)) };
            val
        }
        1 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr1_el2", out(reg) val, options(nostack)) };
            val
        }
        2 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr2_el2", out(reg) val, options(nostack)) };
            val
        }
        3 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr3_el2", out(reg) val, options(nostack)) };
            val
        }
        4 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr4_el2", out(reg) val, options(nostack)) };
            val
        }
        5 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr5_el2", out(reg) val, options(nostack)) };
            val
        }
        6 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr6_el2", out(reg) val, options(nostack)) };
            val
        }
        7 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr7_el2", out(reg) val, options(nostack)) };
            val
        }
        8 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr8_el2", out(reg) val, options(nostack)) };
            val
        }
        9 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr9_el2", out(reg) val, options(nostack)) };
            val
        }
        10 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr10_el2", out(reg) val, options(nostack)) };
            val
        }
        11 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr11_el2", out(reg) val, options(nostack)) };
            val
        }
        12 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr12_el2", out(reg) val, options(nostack)) };
            val
        }
        13 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr13_el2", out(reg) val, options(nostack)) };
            val
        }
        14 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr14_el2", out(reg) val, options(nostack)) };
            val
        }
        15 => {
            let val: u64;
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("mrs {}, ich_lr15_el2", out(reg) val, options(nostack)) };
            val
        }
        _ => 0,
    }
}

#[inline(always)]
unsafe fn write_ich_lr(index: usize, val: u64) {
    match index {
        0 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr0_el2, {}", in(reg) val, options(nostack)) };
        }
        1 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr1_el2, {}", in(reg) val, options(nostack)) };
        }
        2 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr2_el2, {}", in(reg) val, options(nostack)) };
        }
        3 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr3_el2, {}", in(reg) val, options(nostack)) };
        }
        4 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr4_el2, {}", in(reg) val, options(nostack)) };
        }
        5 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr5_el2, {}", in(reg) val, options(nostack)) };
        }
        6 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr6_el2, {}", in(reg) val, options(nostack)) };
        }
        7 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr7_el2, {}", in(reg) val, options(nostack)) };
        }
        8 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr8_el2, {}", in(reg) val, options(nostack)) };
        }
        9 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr9_el2, {}", in(reg) val, options(nostack)) };
        }
        10 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr10_el2, {}", in(reg) val, options(nostack)) };
        }
        11 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr11_el2, {}", in(reg) val, options(nostack)) };
        }
        12 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr12_el2, {}", in(reg) val, options(nostack)) };
        }
        13 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr13_el2, {}", in(reg) val, options(nostack)) };
        }
        14 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr14_el2, {}", in(reg) val, options(nostack)) };
        }
        15 => {
            // SAFETY: caller guarantees execution at EL2 with valid VGIC LR access.
            unsafe { asm!("msr ich_lr15_el2, {}", in(reg) val, options(nostack)) };
        }
        _ => {}
    }
}

#[inline(always)]
fn guest_hcr() -> u64 {
    // VGrp*EIE are level conditions, not notifications of an enable transition.
    // With VENG0/VENG1 set they assert maintenance continuously and prevent the
    // guest from executing. Software-LR EOI maintenance works with En alone.
    ICH_HCR_EN
}

#[inline(always)]
fn guest_vmcr() -> u64 {
    (0xFFu64 << ICH_VMCR_VPMR_SHIFT) | ICH_VMCR_VENG0 | ICH_VMCR_VENG1
}

pub fn probe_vgic() -> usize {
    if super::super::has_el2_monitor() {
        return super::nvhe::list_registers();
    }
    // SAFETY: probing ICH_VTR_EL2 is valid while running the hypervisor at EL2.
    unsafe { ((read_ich_vtr_el2() & 0x1f) as usize) + 1 }
}

pub fn vgic_guest_entry_init(num_lrs: usize) {
    write_vmcr(guest_vmcr());
    for i in 0..num_lrs.min(16) {
        // SAFETY: LR indices are bounded to the architected 16-register maximum.
        unsafe {
            write_ich_lr(i, 0);
        }
    }
    write_hcr(guest_hcr());
    // SAFETY: ISB orders subsequent guest execution after VGIC programming.
    unsafe {
        asm!("isb", options(nostack));
    }
}

pub fn inject_virq(num_lrs: usize, vintid: u32, priority: u8, group1: bool) -> bool {
    let mut lr_val = (vintid as u64) & ICH_LR_VINTID_MASK;
    lr_val |= (priority as u64) << ICH_LR_PRIORITY_SHIFT;
    lr_val |= ICH_LR_STATE_PENDING;
    if group1 {
        lr_val |= ICH_LR_GROUP;
    }

    for i in 0..num_lrs.min(16) {
        // SAFETY: LR indices are bounded to the architected 16-register maximum.
        let current = unsafe { read_ich_lr(i) };
        if current & (3u64 << 62) == ICH_LR_STATE_INVALID {
            // SAFETY: LR indices are bounded to the architected 16-register maximum.
            unsafe {
                write_ich_lr(i, lr_val);
            }
            return true;
        }
    }
    false
}

pub fn inject_shadow_virq(state: &mut VgicState, vintid: u32, priority: u8, group1: bool) -> bool {
    let mut lr_val = (vintid as u64) & ICH_LR_VINTID_MASK;
    lr_val |= (priority as u64) << ICH_LR_PRIORITY_SHIFT;
    lr_val |= ICH_LR_STATE_PENDING;
    if group1 {
        lr_val |= ICH_LR_GROUP;
    }

    for (index, lr) in state
        .lr_shadow
        .iter_mut()
        .take(state.num_lrs.min(16))
        .enumerate()
    {
        if (*lr & ICH_LR_VINTID_MASK) == (vintid as u64)
            && (*lr & (3u64 << 62)) != ICH_LR_STATE_INVALID
        {
            // A detached source may still have an active delivery. Keep its
            // EOI bit and generation until deactivation; a newly bound source
            // must wait rather than overwrite that delivery's completion token.
            if state.resample_generation[index] != 0 {
                return false;
            }
            let old_state = *lr & (3u64 << 62);
            *lr = lr_val;
            if old_state == ICH_LR_STATE_ACTIVE || old_state == ICH_LR_STATE_PENDING_ACTIVE {
                *lr = (*lr & !(3u64 << 62)) | ICH_LR_STATE_PENDING_ACTIVE;
            }
            return true;
        }
    }

    for lr in state.lr_shadow.iter_mut().take(state.num_lrs.min(16)) {
        if (*lr & (3u64 << 62)) == ICH_LR_STATE_INVALID {
            *lr = lr_val;
            return true;
        }
    }

    false
}

pub fn clear_virq(num_lrs: usize, vintid: u32) -> bool {
    for i in 0..num_lrs.min(16) {
        // SAFETY: LR indices are bounded to the architected 16-register maximum.
        let current = unsafe { read_ich_lr(i) };
        if (current & ICH_LR_VINTID_MASK) == (vintid as u64) {
            // SAFETY: LR indices are bounded to the architected 16-register maximum.
            unsafe {
                write_ich_lr(i, 0);
            }
            return true;
        }
    }
    false
}

pub fn clear_shadow_virq(state: &mut VgicState, vintid: u32) -> bool {
    for (index, lr) in state
        .lr_shadow
        .iter_mut()
        .take(state.num_lrs.min(16))
        .enumerate()
    {
        if (*lr & ICH_LR_VINTID_MASK) == (vintid as u64) {
            let old_state = *lr & (3u64 << 62);
            match old_state {
                ICH_LR_STATE_ACTIVE | ICH_LR_STATE_PENDING_ACTIVE => {
                    *lr = (*lr & !(3u64 << 62)) | ICH_LR_STATE_ACTIVE;
                }
                _ => {
                    *lr = 0;
                    state.resample_generation[index] = 0;
                }
            }
            return true;
        }
    }
    false
}

/// Request a maintenance interrupt when this software LR is deactivated.
pub fn arm_resample(state: &mut VgicState, vintid: u32, generation: u64) {
    if generation == 0 {
        return;
    }
    for (index, lr) in state
        .lr_shadow
        .iter_mut()
        .take(state.num_lrs.min(16))
        .enumerate()
    {
        if *lr & ICH_LR_VINTID_MASK == u64::from(vintid) && *lr & (3u64 << 62) != 0 {
            *lr |= ICH_LR_EOI;
            state.resample_generation[index] = generation;
            return;
        }
    }
}

/// Fold guest deactivation exactly once. An active LR (EOImode=1 before DIR)
/// and a pending LR are not completions. Host cancellation clears the token.
pub fn take_resample_completions(state: &mut VgicState) -> [(u32, u64); 16] {
    let mut completed = [(0, 0); 16];
    for index in 0..state.num_lrs.min(16) {
        let lr = state.lr_shadow[index];
        let generation = state.resample_generation[index];
        if generation != 0 && lr & (ICH_LR_HW | (3u64 << 62)) == 0 && lr & ICH_LR_EOI != 0 {
            completed[index] = ((lr & ICH_LR_VINTID_MASK) as u32, generation);
            state.lr_shadow[index] = 0;
            state.resample_generation[index] = 0;
        }
    }
    completed
}

pub fn is_virq_pending(num_lrs: usize, vintid: u32) -> bool {
    for i in 0..num_lrs.min(16) {
        // SAFETY: LR indices are bounded to the architected 16-register maximum.
        let lr = unsafe { read_ich_lr(i) };
        if (lr & ICH_LR_VINTID_MASK) == (vintid as u64)
            && (lr & (3u64 << 62)) != ICH_LR_STATE_INVALID
        {
            return true;
        }
    }
    false
}

pub fn is_shadow_virq_pending(state: &VgicState, vintid: u32) -> bool {
    state
        .lr_shadow
        .iter()
        .take(state.num_lrs.min(16))
        .any(|lr| {
            (*lr & ICH_LR_VINTID_MASK) == (vintid as u64)
                && (*lr & (3u64 << 62)) != ICH_LR_STATE_INVALID
        })
}

pub fn save_lrs(num_lrs: usize, out: &mut [u64; 16]) {
    for i in 0..num_lrs.min(16) {
        // SAFETY: LR indices are bounded to the architected 16-register maximum.
        out[i] = unsafe { read_ich_lr(i) };
    }
    for slot in out.iter_mut().skip(num_lrs.min(16)) {
        *slot = 0;
    }
}

pub fn restore_lrs(num_lrs: usize, vals: &[u64; 16]) {
    for i in 0..num_lrs.min(16) {
        // SAFETY: LR indices are bounded to the architected 16-register maximum.
        unsafe {
            write_ich_lr(i, vals[i]);
        }
    }
}

pub fn read_hcr() -> u64 {
    let val: u64;
    // SAFETY: reading ICH_HCR_EL2 is valid while executing at EL2.
    unsafe {
        asm!("mrs {}, ich_hcr_el2", out(reg) val, options(nostack));
    }
    val
}

pub fn write_hcr(val: u64) {
    // SAFETY: writing ICH_HCR_EL2 is valid while executing at EL2.
    unsafe {
        asm!("msr ich_hcr_el2, {}", in(reg) val, options(nostack));
    }
}

pub fn read_vmcr() -> u64 {
    let val: u64;
    // SAFETY: reading ICH_VMCR_EL2 is valid while executing at EL2.
    unsafe {
        asm!("mrs {}, ich_vmcr_el2", out(reg) val, options(nostack));
    }
    val
}

pub fn write_vmcr(val: u64) {
    // SAFETY: writing ICH_VMCR_EL2 is valid while executing at EL2.
    unsafe {
        asm!("msr ich_vmcr_el2, {}", in(reg) val, options(nostack));
    }
}

pub fn restore_host_vgic(num_lrs: usize, hcr: u64, vmcr: u64) {
    write_hcr(hcr);
    write_vmcr(vmcr);
    for i in 0..num_lrs.min(16) {
        // SAFETY: LR indices are bounded by the hardware-reported ListRegs count.
        unsafe {
            write_ich_lr(i, 0);
        }
    }
    // SAFETY: ISB orders the restored host VGIC state before host execution resumes.
    unsafe {
        asm!("isb", options(nostack));
    }
}

pub fn restore_guest_state(state: &VgicState) {
    if super::super::has_el2_monitor() {
        super::nvhe::load_vgic(state);
        return;
    }
    write_vmcr(state.vmcr);
    restore_lrs(state.num_lrs, &state.lr_shadow);
    write_hcr(state.hcr);
    // SAFETY: ISB orders subsequent guest execution after restoring VGIC state.
    unsafe {
        asm!("isb", options(nostack));
    }
}

pub fn save_guest_state(state: &mut VgicState) {
    if super::super::has_el2_monitor() {
        super::nvhe::store_vgic(state);
        return;
    }
    state.hcr = read_hcr();
    state.vmcr = read_vmcr();
    save_lrs(state.num_lrs, &mut state.lr_shadow);
}

/// Whether a shadow list register holds `vintid`, pending or active. If so,
/// the guest's EOI raises the maintenance interrupt, and the next call returns
/// false.
pub(super) fn arm_shadow_eoi(state: &mut VgicState, vintid: u32) -> bool {
    let mut in_flight = false;
    for lr in state.lr_shadow.iter_mut().take(state.num_lrs.min(16)) {
        if *lr & ICH_LR_VINTID_MASK != u64::from(vintid) {
            continue;
        }
        if *lr & (3u64 << 62) == ICH_LR_STATE_INVALID {
            // Left in place, it would keep raising the interrupt.
            *lr = 0;
        } else {
            *lr |= ICH_LR_EOI;
            in_flight = true;
        }
    }
    in_flight
}

#[cfg(test)]
mod resample_tests {
    use super::*;

    #[test_case]
    fn resample_requires_deactivation_and_is_consumed_once() {
        let mut state = VgicState::new(1);
        assert_eq!(state.hcr & (ICH_HCR_VGRP0EIE | ICH_HCR_VGRP1EIE), 0);
        assert_ne!(state.hcr & ICH_HCR_EN, 0);
        assert!(inject_shadow_virq(&mut state, 40, 0x80, true));
        arm_resample(&mut state, 40, 7);
        assert_ne!(state.lr_shadow[0] & ICH_LR_EOI, 0);
        assert_eq!(take_resample_completions(&mut state), [(0, 0); 16]);
        state.lr_shadow[0] = (state.lr_shadow[0] & !(3 << 62)) | ICH_LR_STATE_ACTIVE;
        // EOImode=1's priority drop alone does not deactivate the IRQ.
        assert_eq!(take_resample_completions(&mut state), [(0, 0); 16]);
        state.lr_shadow[0] &= !(3 << 62);
        assert_eq!(take_resample_completions(&mut state)[0], (40, 7));
        assert_eq!(take_resample_completions(&mut state), [(0, 0); 16]);
        assert_eq!(state.lr_shadow[0], 0);
    }

    #[test_case]
    fn host_cancel_and_lr_exhaustion_do_not_report_guest_completion() {
        let mut state = VgicState::new(1);
        assert!(inject_shadow_virq(&mut state, 40, 0x80, true));
        arm_resample(&mut state, 40, 3);
        assert!(!inject_shadow_virq(&mut state, 41, 0x80, true));
        arm_resample(&mut state, 41, 4);
        assert_eq!(state.resample_generation[0], 3);
        assert!(clear_shadow_virq(&mut state, 40));
        assert_eq!(take_resample_completions(&mut state), [(0, 0); 16]);
        assert_eq!(state.resample_generation[0], 0);
        assert!(inject_shadow_virq(&mut state, 41, 0x80, true));
        arm_resample(&mut state, 41, 4);
        state.lr_shadow[0] &= !(3 << 62);
        assert_eq!(take_resample_completions(&mut state)[0], (41, 4));
    }

    #[test_case]
    fn rebind_waits_for_old_active_delivery_before_reusing_its_lr() {
        let mut state = VgicState::new(1);
        assert!(inject_shadow_virq(&mut state, 40, 0x80, true));
        arm_resample(&mut state, 40, 3);
        state.lr_shadow[0] = (state.lr_shadow[0] & !(3 << 62)) | ICH_LR_STATE_ACTIVE;
        assert!(clear_shadow_virq(&mut state, 40));
        assert!(!inject_shadow_virq(&mut state, 40, 0x80, true));
        assert_eq!(state.resample_generation[0], 3);
        assert_ne!(state.lr_shadow[0] & ICH_LR_EOI, 0);
        state.lr_shadow[0] &= !(3 << 62);
        assert_eq!(take_resample_completions(&mut state)[0], (40, 3));
        assert!(inject_shadow_virq(&mut state, 40, 0x80, true));
        arm_resample(&mut state, 40, 4);
        state.lr_shadow[0] &= !(3 << 62);
        assert_eq!(take_resample_completions(&mut state)[0], (40, 4));
    }

    #[test_case]
    fn shadow_eoi_is_armed_while_in_flight_and_cleared_after() {
        let mut state = VgicState::new(4);
        assert!(!arm_shadow_eoi(&mut state, 27));
        assert!(inject_shadow_virq(&mut state, 27, 0x80, true));
        assert!(arm_shadow_eoi(&mut state, 27));
        assert_ne!(state.lr_shadow[0] & ICH_LR_EOI, 0);
        // The guest acknowledged it, then completed it.
        state.lr_shadow[0] = (state.lr_shadow[0] & !(3 << 62)) | ICH_LR_STATE_ACTIVE;
        assert!(arm_shadow_eoi(&mut state, 27));
        state.lr_shadow[0] &= !(3 << 62);
        assert!(!arm_shadow_eoi(&mut state, 27));
        assert_eq!(state.lr_shadow[0], 0);
    }
}
