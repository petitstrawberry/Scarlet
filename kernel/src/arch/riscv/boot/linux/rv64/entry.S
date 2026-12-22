// SBI ordered boot: a0 = physical hart ID, a1 = physical FDT, satp = 0.
// This runs at the physical load address, which only has to be page aligned.
// Until the jump at the end it uses only PC-relative addresses and no stack.
//
// s0: hart ID, s1: FDT, s2: the image's physical address, s3: its link address
// less that, s4: root table, s5: next free table, s6: end of the tables.
.section .init.sbi_entry, "ax"
.option push
.option norelax
.option nopic
.balign 8
.global _sbi_start
_sbi_start:
    csrci sstatus, 2
    csrw sie, zero
    csrw sscratch, zero
    mv s0, a0
    mv s1, a1

    // The image is mapped with 2 MiB pages, so move it up to the next 2 MiB
    // boundary. The copy goes from the end down, and this code stays intact
    // meanwhile: it is in the first page, and the image moves by at least one.
    // .bss is cleared later.
    lla s2, __KERNEL_SPACE_START
    li t0, 0x1fffff
    add t1, s2, t0
    not t0, t0
    and t1, t1, t0
    sub t1, t1, s2
    beqz t1, 2f
    lla t2, __BSS_START
    addi t2, t2, 7
    andi t2, t2, -8
    add t3, t2, t1
1:
    addi t2, t2, -8
    addi t3, t3, -8
    ld t4, 0(t2)
    sd t4, 0(t3)
    bgtu t2, s2, 1b
    fence.i
    lla t0, 2f
    add t0, t0, t1
    jr t0
.global __IMAGE_MOVE_END
__IMAGE_MOVE_END:

2:
    lla s2, __KERNEL_SPACE_START
    lla t0, 20f
    ld t1, 0(t0)
    sub s3, t1, s2
    lla s4, {tables}
    li t0, {tables_size}
    add s6, s4, t0
    mv t0, s4
3:
    sd zero, 0(t0)
    addi t0, t0, 8
    bltu t0, s6, 3b
    li t0, 4096
    add s5, s4, t0

    // The image at its link address, and at its physical address for the code
    // that runs right after paging is on.
    lla t0, 20f
    ld a0, 0(t0)
    ld a2, 8(t0)
    mv a1, s2
    li a3, {image_flags}
    jal a7, 5f
    lla t0, 20f
    ld a2, 8(t0)
    sub a2, a2, s3
    mv a0, s2
    mv a1, s2
    jal a7, 5f
    // The FDT, at most 2 MiB, read-only at its physical address.
    li t0, -0x200000
    and a0, s1, t0
    mv a1, a0
    li t0, 0x400000
    add a2, a0, t0
    li a3, {fdt_flags}
    jal a7, 5f

    srli t0, s4, 12
    li t1, 9 << 60
    or t0, t0, t1
    sfence.vma
    csrw satp, t0
    sfence.vma
    // A hart without Sv48 ignores the write.
    csrr t1, satp
    bne t0, t1, 9f

    lla sp, {stack}
    li t0, {stack_size}
    add sp, sp, t0
    add sp, sp, s3
    mv a0, s0
    mv a1, s1
    mv a2, s2
    lla t0, 20f
    ld t0, 16(t0)
    jr t0

// Maps [a0, a2) to a1 onwards with 2 MiB pages of flags a3. A page that is
// already mapped stays as it is. Returns to a7.
5:
    bgeu a0, a2, 8f
    mv t0, s4
    li t1, 39
6:
    srl t2, a0, t1
    andi t2, t2, 511
    slli t2, t2, 3
    add t2, t2, t0
    ld t3, 0(t2)
    bnez t3, 7f
    bgeu s5, s6, 9f
    srli t3, s5, 2
    ori t3, t3, 1
    sd t3, 0(t2)
    li t4, 4096
    add s5, s5, t4
7:
    srli t0, t3, 10
    slli t0, t0, 12
    addi t1, t1, -9
    li t4, 21
    bne t1, t4, 6b
    srl t2, a0, t1
    andi t2, t2, 511
    slli t2, t2, 3
    add t2, t2, t0
    ld t3, 0(t2)
    bnez t3, 10f
    srli t3, a1, 2
    or t3, t3, a3
    sd t3, 0(t2)
10:
    li t4, 0x200000
    add a0, a0, t4
    add a1, a1, t4
    j 5b
8:
    jr a7
// No Sv48, or too few tables, which their number rules out.
9:
    wfi
    j 9b

.balign 8
20:
    .dword __KERNEL_SPACE_START
    .dword __KERNEL_SPACE_END
    .dword {rust_entry}
.option pop
