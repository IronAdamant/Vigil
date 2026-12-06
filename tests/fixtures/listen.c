/* An idle server: bound and listening, no client, no output after the banner. */
#include <stdio.h>
#include <unistd.h>
#include <string.h>
#include <netinet/in.h>
#include <arpa/inet.h>
#include <sys/socket.h>
int main(void){ setvbuf(stdout,NULL,_IOLBF,0);
 int s=socket(AF_INET,SOCK_STREAM,0); struct sockaddr_in a; memset(&a,0,sizeof a);
 a.sin_family=AF_INET; a.sin_addr.s_addr=htonl(INADDR_LOOPBACK); a.sin_port=0;
 if(bind(s,(struct sockaddr*)&a,sizeof a)||listen(s,8)) return 1;
 socklen_t n=sizeof a; getsockname(s,(struct sockaddr*)&a,&n);
 printf("listening on 127.0.0.1:%d\n",ntohs(a.sin_port));
 for(;;) pause();
}
