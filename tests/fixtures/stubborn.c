/* Ignores SIGTERM: the kill has to escalate to SIGKILL. */
#include <stdio.h>
#include <signal.h>
#include <unistd.h>
int main(void){ setvbuf(stdout,NULL,_IOLBF,0); signal(SIGTERM,SIG_IGN);
 printf("holding on\n"); for(;;) pause(); }
