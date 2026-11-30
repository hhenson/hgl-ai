/* hgl-ai#404 probe client: process information through libproc, which needs
   no setuid tool (ps cannot be exec'd inside a profile).
   pinfo PID : exit 0 if libproc returns the path or the BSD info of PID.
   Prints nothing. */
#include <libproc.h>
#include <stdlib.h>
int main(int argc, char **argv) {
  if (argc != 2) return 2;
  int pid = atoi(argv[1]);
  char path[PROC_PIDPATHINFO_MAXSIZE];
  struct proc_bsdinfo info;
  if (proc_pidpath(pid, path, sizeof path) > 0) return 0;
  if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, sizeof info) == (int)sizeof info) return 0;
  return 1;
}
