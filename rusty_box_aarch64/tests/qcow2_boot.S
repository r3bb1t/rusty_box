// Original test kernel. Assemble this Image with GNU AArch64 binutils:
// aarch64-linux-gnu-as qcow2_boot.S -o /tmp/qcow2-boot.o
// aarch64-linux-gnu-ld -Ttext=0 /tmp/qcow2-boot.o -o /tmp/qcow2-boot.elf
// aarch64-linux-gnu-objcopy -O binary /tmp/qcow2-boot.elf qcow2_boot.bin
.section .text
.global _start
_start:
    b entry
    nop
    .quad 0x80000
    .quad image_end - _start
    .quad 8
    .quad 0, 0, 0
    .ascii "ARM\x64"
    .long 0

entry:
    // The device is at a different slot on each implementation of virt.
    mov x19, #0x0a000000
    mov w2, #32
    mov w28, #'D'
find_disk:
    ldr w0, [x19, #8]
    cmp w0, #2
    b.eq disk_found
    add x19, x19, #0x200
    subs w2, w2, #1
    b.ne find_disk
    b fail

disk_found:
    ldr w0, [x19, #4]
    cmp w0, #2
    b.ne fail
    // Reset, acknowledge, claim the driver, then enable VERSION_1 and FLUSH.
    mov w28, #'F'
    str wzr, [x19, #0x70]
    mov w0, #1
    str w0, [x19, #0x70]
    mov w1, #3
    str w1, [x19, #0x70]
    str w0, [x19, #0x14]
    ldr w1, [x19, #0x10]
    tbz w1, #0, fail
    str w0, [x19, #0x24]
    str w0, [x19, #0x20]
    str wzr, [x19, #0x14]
    ldr w1, [x19, #0x10]
    tbz w1, #9, fail
    str wzr, [x19, #0x24]
    mov w1, #0x200
    str w1, [x19, #0x20]
    mov w1, #11
    str w1, [x19, #0x70]
    ldr w1, [x19, #0x70]
    tbz w1, #3, fail

    mov w28, #'Q'
    adr x20, descriptors
    adr x21, request
    adr x22, data
    adr x23, available
    adr x24, used
    adr x25, status
    mov w26, #0
    str wzr, [x19, #0x30]
    ldr w0, [x19, #0x34]
    cmp w0, #8
    b.lo fail
    mov w0, #8
    str w0, [x19, #0x38]
    str w20, [x19, #0x80]
    str w23, [x19, #0x90]
    str w24, [x19, #0xa0]
    mov w0, #1
    str w0, [x19, #0x44]
    mov w0, #15
    str w0, [x19, #0x70]

    mov w28, #'R'
    mov w0, #0
    mov w1, #3
    bl submit
    ldrb w9, [x22]
    sub w10, w9, #0x51
    cmp w10, #1
    b.hi fail
    add w10, w9, #1
    mov x11, x22
    add x12, x22, #512
sector_byte:
    ldrb w13, [x11]
    cmp w13, w9
    b.ne fail
    strb w10, [x11], #1
    cmp x11, x12
    b.ne sector_byte

    mov w28, #'W'
    mov w0, #1
    mov w1, #1
    bl submit
    mov w28, #'S'
    mov w0, #4
    mov w1, #0
    bl submit
    adr x8, success
    b console

// Submit one request and reuse its descriptor chain only after completion.
// w0 is the operation and w1 the data descriptor flags (zero for a flush).
submit:
    str w0, [x21]
    str x21, [x20]
    mov w2, #16
    str w2, [x20, #8]
    mov w2, #1
    strh w2, [x20, #12]
    cmp w1, #0
    cset w2, eq
    add w2, w2, #1
    strh w2, [x20, #14]
    str x22, [x20, #16]
    mov w2, #512
    str w2, [x20, #24]
    strh w1, [x20, #28]
    mov w2, #2
    strh w2, [x20, #30]
    str x25, [x20, #32]
    mov w2, #1
    str w2, [x20, #40]
    mov w2, #2
    strh w2, [x20, #44]
    mov w2, #255
    strb w2, [x25]
    add w26, w26, #1
    dmb sy
    strh w26, [x23, #2]
    dmb sy
    str wzr, [x19, #0x50]
wait_used:
    ldrh w2, [x24, #2]
    cmp w2, w26
    b.ne wait_used
    dmb sy
    ldrb w2, [x25]
    cbnz w2, fail
    ret

fail:
    adr x8, failure
    strb w28, [x8, #5]
console:
    mov x5, #0x09000000
    str wzr, [x5, #0x30]
    mov w0, #13
    str w0, [x5, #0x24]
    mov w0, #1
    str w0, [x5, #0x28]
    mov w0, #0x70
    str w0, [x5, #0x2c]
    mov w0, #0x301
    str w0, [x5, #0x30]
next_char:
    ldrb w0, [x8], #1
    cbz w0, finish
wait_uart:
    ldr w1, [x5, #0x18]
    tbnz w1, #5, wait_uart
    str w0, [x5]
    b next_char
finish:
    ldr w1, [x5, #0x18]
    tbnz w1, #3, finish
    movz w0, #0x8400, lsl #16
    movk w0, #8
    hvc #0
halt:
    wfi
    b halt

success: .asciz "QCOW2 ARM OK\n"
failure: .asciz "FAIL ?\n"
.balign 16
descriptors: .zero 128
available: .zero 22
.balign 4
used: .zero 70
.balign 16
request: .zero 16
data: .zero 512
status: .byte 0
image_end:
