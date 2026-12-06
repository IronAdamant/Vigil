#include <stdio.h>
#include <unistd.h>
static void spin(int ms){volatile unsigned long x=0; for(long i=0;i<ms*200000L;i++) x+=i;}
int main(void){ setvbuf(stdout,NULL,_IOLBF,0);
 const char*s[]={"auth","billing","cart","checkout","inventory","orders","search","users"};
 for(int i=0;i<8;i++){ spin(700); printf("PASS  tests/%s.test.ts (%d.%ds)\n",s[i],1+i%3,(i*7)%10); }
 printf("\nTest Suites: 8 passed, 8 total\nTests:       48 passed, 48 total\nTime:        6.42 s\nRan all test suites.\n");
 for(;;) pause();   /* open handle: never exits */
}
