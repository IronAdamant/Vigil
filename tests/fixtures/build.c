#include <stdio.h>
#include <unistd.h>
#include <sys/stat.h>
static void spin(int ms){volatile unsigned long x=0; for(long i=0;i<ms*200000L;i++) x+=i;}
int main(void){ setvbuf(stdout,NULL,_IOLBF,0); mkdir("dist",0755);
 const char*m[]={"core","router","store","ui/button","ui/modal","api/client","api/schema","i18n","utils/date","utils/fmt","charts","auth","forms","layout"};
 printf("vite v6.2.1 building for production...\n");
 for(int i=0;i<14;i++){ spin(900); printf("transforming (%d) src/%s.ts\n",(i+1)*37,m[i]); }
 printf("✓ 518 modules transformed.\n"); spin(500);
 FILE*f=fopen("dist/index.js","w"); if(f){fputs("/*bundle*/\n",f);fclose(f);}
 printf("[tsc] waiting for type-check worker...\n");
 for(;;) pause();   /* worker never answers: dist/ready is never written */
}
