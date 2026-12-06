#include <stdio.h>
#include <unistd.h>
#include <sys/stat.h>
int main(void){ mkdir("logs",0755); mkdir("out",0755);
 FILE*l=fopen("logs/ingest.log","a"); FILE*o=fopen("out/rows.csv","w"); if(!l||!o) return 1;
 setvbuf(l,NULL,_IOLBF,0);
 fprintf(o,"id,name\n");
 for(int b=1;b<=6;b++){ sleep(2); for(int r=0;r<500;r++) fprintf(o,"%d,row%d\n",b*1000+r,r); fflush(o); fprintf(l,"batch %d/12 ok (500 rows)\n",b); }
 return 0;   /* exits after batch 6 of 12, without an error and without INGEST DONE */
}
