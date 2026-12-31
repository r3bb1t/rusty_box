.text
.global _start
_start:
    mov x0, #0x452a
    movk x0, #0xa57, lsl #16
    mov x1, #0x2637
    mov x2, #0x40000000
    add x2, x2, #0x400
    mov sp, x2
    msr sp_el0, x1
    mov x3, #0x300000
    msr cpacr_el1, x3
    isb
    dup v4.2d, x0
    mov x5, #0x1000000
    msr fpcr, x5
    mov x5, #0x8000000
    msr fpsr, x5
    mov x5, #0x1234
    msr tpidr_el1, x5
    mov x5, #0x3f
    msr cntkctl_el1, x5
    mov x5, #1
    lsl x5, x5, #60
    msr cntv_cval_el0, x5
    mov x5, #1
    msr cntv_ctl_el0, x5
    str w0, [x2]
.ifdef CHECKPOINT_ACTIVE_FLASH
    mov x8, #0x04000000
    mov w9, #0xe8
    str w9, [x8]
    mov w9, #1
    str w9, [x8]
    mov w9, #0x1234
    movk w9, #0xabcd, lsl #16
    str w9, [x8]
.endif
.ifdef CHECKPOINT_ACTIVE_GIC
    mov x12, #0x08000000
    mov x13, #0x08010000
    mov w14, #1
    str w14, [x12]
    str w14, [x13]
    mov w14, #0xff
    str w14, [x13, #4]
    mov w14, #0x1020
    str w14, [x12, #0x424]
    mov w14, #0x30
    str w14, [x12, #0x104]
    mov w14, #0x10
    str w14, [x12, #0x204]
    ldr w15, [x13, #0xc]
    mov w14, #0x20
    str w14, [x12, #0x204]
.ifdef CHECKPOINT_ACTIVE_GED
    mov w14, #0x80000
    str w14, [x12, #0xc08]
.endif
.endif
    mov x6, #0x9000000
.ifdef CHECKPOINT_ACTIVE_UART
    mov x11, #0x9010000
    mov w16, #0x2468
    movk w16, #0x1357, lsl #16
    str w16, [x11, #8]
    str w16, [x11, #4]
    mov w17, #1
    str w17, [x11, #0x10]
.ifdef CHECKPOINT_ACTIVE_GPEX
    mov x19, #0x10000000
    movk x19, #0x40, lsl #32
    mov w20, #0xffff
    strh w20, [x19, #4]
    mov w20, #0xa5
    strb w20, [x19, #0xc]
    mov w20, #0x5a
    strb w20, [x19, #0x40]
.endif
    mov w7, #0x70
    str w7, [x6, #0x2c]
    mov w7, #0x10
    str w7, [x6, #0x38]
    mov w7, #0x80
    str w7, [x6, #0x30]
    mov w7, #'I'
1:
    str w7, [x6]
    add w7, w7, #1
    cmp w7, #'Y'
    b.ne 1b
    // The host releases this gate by reading one byte from the full FIFO.
2:
    ldr w7, [x6, #0x18]
    tbnz w7, #6, 2b
    ldr w10, [x2]
    cmp w10, w0
    b.eq 5f
    mov w7, #'?'
    str w7, [x6]
5:
    mov w7, #0x301
    str w7, [x6, #0x30]
3:
    ldr w7, [x6, #0x40]
    tbz w7, #4, 4f
    ldr w7, [x6]
    str w7, [x6]
    b 3b
4:
    ldr w7, [x6, #0x18]
    str w7, [x6]
    ldr w7, [x6, #0x40]
    str w7, [x6]
    ldr w18, [x11, #0x18]
    cbz w18, 6f
    str wzr, [x11, #0xc]
    ldr w18, [x11]
    cmp w18, w16
    b.ne 6f
    mov w20, #0x20
    str w20, [x12, #0x284]
    mov w20, #36
    str w20, [x13, #0x10]
    mov w20, #4
    str w20, [x12, #0x104]
    mov w23, #0
    msr vbar_el1, xzr
    msr daifclr, #2
    isb
10:
    cbz w23, 10b
    cmp w23, #34
    b.ne 6f
    ldr w18, [x11, #0x14]
    cbnz w18, 6f
    mov w7, #'R'
    b 7f
6:
    mov w7, #'?'
7:
    str w7, [x6]
.ifdef CHECKPOINT_ACTIVE_GPEX
    mov w22, #0x1b36
    movk w22, #8, lsl #16
    ldr w20, [x19]
    cmp w20, w22
    b.ne 8f
    ldrh w20, [x19, #4]
    cmp w20, #0x507
    b.ne 8f
    ldrb w20, [x19, #0xc]
    cmp w20, #0xa5
    b.ne 8f
    ldrb w20, [x19, #0x40]
    cmp w20, #0x5a
    b.ne 8f
    ldr w20, [x19, #0x100]
    cmn w20, #1
    b.ne 8f
    add x21, x19, #0x8, lsl #12
    ldr w20, [x21]
    cmn w20, #1
    b.ne 8f
    str wzr, [x19]
    ldr w20, [x19]
    cmp w20, w22
    b.ne 8f
    strh wzr, [x19, #4]
    ldrh w20, [x19, #4]
    cbnz w20, 8f
    mov w7, #'P'
    b 9f
8:
    mov w7, #'?'
9:
    str w7, [x6]
.endif
.ifdef CHECKPOINT_ACTIVE_GED
    bl 11f
.endif
    mov w7, #'!'
    str w7, [x6]
.else
    mov w7, #0x58
    str w7, [x6]
.endif
1:
    b 1b
.ifdef CHECKPOINT_ACTIVE_UART
    // VBAR_EL1 is zero. This is the EL1h IRQ vector.
    .org 0x280
    ldr w23, [x13, #0xc]
    str w17, [x11, #0x1c]
    str w23, [x13, #0x10]
    eret
.endif
.ifdef CHECKPOINT_ACTIVE_GED
11:
    mov x24, #0x9080000
    ldr w7, [x24]
    str w7, [x6]
    ldr w7, [x24]
    str w7, [x6]
    ret
.endif
