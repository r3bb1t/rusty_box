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
.ifdef CHECKPOINT_ACTIVE_BLOCK
    bl 12f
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
    nop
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
.ifdef CHECKPOINT_ACTIVE_BLOCK
    bl 13f
.endif
    mov w7, #'!'
    str w7, [x6]
.else
    mov w7, #0x58
    str w7, [x6]
.endif
1:
.ifdef CHECKPOINT_NATIVE_ROUNDTRIP
    b roundtrip_write
.else
    b 1b
.endif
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
.ifdef CHECKPOINT_ACTIVE_BLOCK
12:
    mov x25, #0xa000000
    add x25, x25, #3, lsl #12
    add x25, x25, #0xe00
    mov x26, #0x40000000
    add x26, x26, #0x10, lsl #12
    add x27, x26, #1, lsl #12
    add x28, x27, #1, lsl #12
    add x29, x26, #0x100
    at s1e1r, x26
    isb
    mrs x20, par_el1
    str x20, [x26, #0x510]
    str wzr, [x25, #0x70]
    mov w20, #1
    str w20, [x25, #0x70]
    mov w20, #3
    str w20, [x25, #0x70]
    str wzr, [x25, #0x14]
    ldr w20, [x25, #0x10]
    str w20, [x26, #0x500]
    mov w20, #1
    str w20, [x25, #0x14]
    ldr w20, [x25, #0x10]
    str w20, [x26, #0x504]
    mov w20, #1
    str w20, [x25, #0x24]
    str w20, [x25, #0x20]
    mov w20, #0xb
    str w20, [x25, #0x70]
    str wzr, [x25, #0x30]
    ldr w20, [x25, #0x34]
    str w20, [x26, #0x508]
    mov w20, #8
    str w20, [x25, #0x38]
    str w26, [x25, #0x80]
    str w27, [x25, #0x90]
    str w28, [x25, #0xa0]
    mov w20, #1
    str w20, [x25, #0x44]
    add x24, x26, #0x200
    add x20, x26, #0x400
    str x29, [x26]
    str x24, [x26, #0x10]
    str x20, [x26, #0x20]
    mov w20, #16
    str w20, [x26, #0x8]
    mov w20, #1
    strh w20, [x26, #0xc]
    strh w20, [x26, #0xe]
    mov w20, #512
    str w20, [x26, #0x18]
    mov w20, #3
    strh w20, [x26, #0x1c]
    mov w20, #2
    strh w20, [x26, #0x1e]
    strh w20, [x26, #0x2c]
    mov w20, #1
    str w20, [x26, #0x28]
    mov w20, #0xf
    str w20, [x25, #0x70]
    mov w20, #1
    b 14f
13:
    mrs x20, par_el1
    ldr x21, [x26, #0x510]
    cmp x20, x21
    b.ne 16f
    mrs x20, rvbar_el1
    cbnz x20, 16f
    mrs x20, tpidr_el1
    mov x21, #0x1234
    cmp x20, x21
    b.ne 16f
    mrs x20, cntfrq_el0
    mov w21, #0xaca0
    movk w21, #0x03b9, lsl #16
    cmp x20, x21
    b.ne 16f
    mrs x20, cntv_ctl_el0
    tbz x20, #0, 16f
    mov w20, #0x6789
    movk w20, #0xef01, lsl #16
    str w20, [x8, #4]
    mov w20, #0xd0
    str w20, [x8]
    mov w20, #0xff
    str w20, [x8]
    ldr w20, [x8]
    mov w21, #0x1234
    movk w21, #0xabcd, lsl #16
    cmp w20, w21
    b.ne 16f
    ldr w20, [x8, #4]
    mov w21, #0x6789
    movk w21, #0xef01, lsl #16
    cmp w20, w21
    b.ne 16f
    mov w20, #7
    str w20, [x25, #0x14]
    ldr w20, [x25, #0x10]
    ldr w21, [x26, #0x504]
    cmp w20, w21
    b.ne 16f
    mov w20, #0x400
    str w20, [x25, #0x30]
    ldr w20, [x25, #0x34]
    ldr w21, [x26, #0x508]
    cmp w20, w21
    b.ne 16f
    ldr w20, [x25, #0x100]
    cmp w20, #0x8, lsl #12
    b.ne 16f
    ldr w20, [x25, #0x110]
    mov w21, #32
    movk w21, #0x3f10, lsl #16
    cmp w20, w21
    b.ne 16f
    ldr w20, [x25, #0x114]
    cmp w20, #512
    b.ne 16f
    ldr w20, [x25, #0x60]
    tbz w20, #0, 16f
    mov w20, #1
    str w20, [x25, #0x64]
    mov w20, #2
    b 18f
14:
    mov w21, #0xff
    strb w21, [x26, #0x400]
    str w21, [x26, #0x200]
    dmb oshst
    strh w20, [x27, #2]
    dmb oshst
18:
    str wzr, [x25, #0x50]
15:
    ldrh w21, [x28, #2]
    cmp w21, w20
    b.ne 15b
    dmb oshld
    ldrb w21, [x26, #0x400]
    cbnz w21, 16f
    ldr w21, [x26, #0x200]
    cmp w20, #1
    b.eq 17f
    mov w20, #0xb426
    cmp w21, w20
    b.ne 16f
    mov w7, #'D'
    str w7, [x6]
    ret
17:
    mov w20, #0x5413
    cmp w21, w20
    b.ne 16f
    mov w20, #1
    str x20, [x29, #8]
    mov w21, #0xff
    strb w21, [x26, #0x400]
    str w21, [x26, #0x200]
    dmb oshst
    mov w20, #2
    strh w20, [x27, #2]
    dmb oshst
    ret
16:
    mov w7, #'?'
    str w7, [x6]
    ret
.endif

.ifdef CHECKPOINT_NATIVE_ROUNDTRIP
roundtrip_write:
    mov w20, #1
    str w20, [x29]
    mov w20, #2
    str x20, [x29, #8]
    mov w20, #1
    strh w20, [x26, #0x1c]
    str w20, [x25, #0x64]
    mov w20, #0xff
    strb w20, [x26, #0x400]
    dmb oshst
    mov w20, #3
    strh w20, [x27, #2]
    dmb oshst
    str wzr, [x25, #0x50]
1:
    ldrh w21, [x28, #2]
    cmp w21, w20
    b.ne 1b
    dmb oshld
    ldrb w21, [x26, #0x400]
    cbnz w21, roundtrip_failure
    mov w20, #0x200
    str w20, [x12, #0xc04]
    mov w20, #0x100000
    str w20, [x12, #0x100]
    msr daifset, #2
    str w20, [x12, #0x200]
roundtrip_check:
    ldr w21, [x12, #0xc04]
    cmp w21, #0x200
    b.ne roundtrip_failure
    ldr w21, [x12, #0x100]
    tbz w21, #20, roundtrip_failure
    ldr w21, [x12, #0x200]
    tbz w21, #20, roundtrip_failure
    str wzr, [x29]
    str wzr, [x26, #0x200]
    mov w20, #3
    strh w20, [x26, #0x1c]
    mov w20, #0xff
    strb w20, [x26, #0x400]
    dmb oshst
    mov w20, #4
    strh w20, [x27, #2]
    dmb oshst
    str wzr, [x25, #0x50]
1:
    ldrh w21, [x28, #2]
    cmp w21, w20
    b.ne 1b
    dmb oshld
    ldrb w21, [x26, #0x400]
    cbnz w21, roundtrip_failure
    ldr w20, [x26, #0x200]
    mov w21, #0xb426
    cmp w20, w21
    b.ne roundtrip_failure
    mov w7, #'~'
    b 2f
roundtrip_failure:
    mov w7, #'?'
2:
    str w7, [x6]
    tbnz w0, #31, 4f
3:
    b 3b
4:
    hvc #0
.endif
