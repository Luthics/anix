.section .text.entry,"ax",@progbits
.global _start
_start:
    cld
    mov eax, esp
    and esp, -16
    sub esp, 12
    push eax
    call rust_main
    mov ebx, eax
    mov eax, 1
    int 0x80

.section .text.syscall,"ax",@progbits
.global syscall3
syscall3:
    push ebx
    mov eax, [esp + 8]
    mov ebx, [esp + 12]
    mov ecx, [esp + 16]
    mov edx, [esp + 20]
    int 0x80
    pop ebx
    ret

.global syscall5
syscall5:
    push ebx
    push esi
    push edi
    mov eax, [esp + 16]
    mov ebx, [esp + 20]
    mov ecx, [esp + 24]
    mov edx, [esp + 28]
    mov esi, [esp + 32]
    mov edi, [esp + 36]
    int 0x80
    pop edi
    pop esi
    pop ebx
    ret
