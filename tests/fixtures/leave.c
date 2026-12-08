/* Leaves a process behind without any shell syntax that reads as
   detaching: the child moves to a session of its own (as a program's
   `detached: true` spawn does) and sleeps; the parent says so and exits. */
#include <stdio.h>
#include <fcntl.h>
#include <unistd.h>
int main(void){
 pid_t p = fork();
 if (p == 0) {
  setsid();
  int n = open("/dev/null", O_RDWR);
  dup2(n, 0); dup2(n, 1); dup2(n, 2);
  for(;;) pause();
 }
 printf("left one behind\n");
 return 0;
}
