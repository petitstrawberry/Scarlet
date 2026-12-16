/* Minimal printf/malloc hello world used for the offline C link check. */
extern void *malloc(unsigned long size);
extern int printf(const char *format, ...);

int hello_main(void) {
    char *buffer = (char *)malloc(64);
    if (buffer != 0) {
        buffer[0] = 'o';
        buffer[1] = 'k';
        buffer[2] = 0;
    }
    printf("hello from linked C: printf/malloc %s %p\n", buffer ? buffer : "failed",
           (void *)buffer);
    return 0;
}
