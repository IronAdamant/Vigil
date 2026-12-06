/* CPU-bound, no output: long-running but busy, never idle. */
int main(void){ volatile unsigned long x=0; for(;;) x++; }
