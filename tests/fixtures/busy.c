/* Busy: a line of output every 300 ms, forever (a migration that is working). */
#include <stdio.h>
#include <unistd.h>
int main(void){ setvbuf(stdout,NULL,_IOLBF,0);
 for(long i=1;;i++){ printf("migrated %ld rows\n",i*100); usleep(300000); }
}
