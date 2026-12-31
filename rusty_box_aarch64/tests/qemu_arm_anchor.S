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
.endif
    mov x6, #0x9000000
    mov w7, #0x58
    str w7, [x6]
1:
    b 1b
