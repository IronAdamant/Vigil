/* Stands in for Claude Code above a Bash call: a program whose environment
   macOS shows, which starts its arguments in a process group of their own
   and waits for them. The shell it starts (an Apple binary) has its
   environment hidden. Like Claude Code, it does not keep the task's output
   open itself: only the shell writes it. */
#include <fcntl.h>
#include <sys/wait.h>
#include <unistd.h>
int main(int argc, char **argv){ if (argc < 2) return 2;
 pid_t p = fork(); if (p < 0) return 1;
 if (p == 0) { setpgid(0, 0); execv(argv[1], argv + 1); _exit(127); }
 int null = open("/dev/null", O_WRONLY); dup2(null, 1); dup2(null, 2);
 int st = 0; waitpid(p, &st, 0); return WIFEXITED(st) ? WEXITSTATUS(st) : 1; }
