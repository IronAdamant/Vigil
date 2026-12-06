#include <stdio.h>
#include <unistd.h>
static void spin(int ms){volatile unsigned long x=0; for(long i=0;i<ms*200000L;i++) x+=i;}
int main(void){ setvbuf(stdout,NULL,_IOLBF,0);
 printf("> app@0.4.2 dev\n> next dev -p 5173\n\n  ▲ Next.js 15.1.0\n  - Local: http://localhost:5173\n\n ○ Compiling / ...\n");
 spin(2000);
 for(;;) pause();   /* never prints 'ready', never binds */
}
