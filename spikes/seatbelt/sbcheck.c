/* Doctor probe sketch, hgl-ai#404 section 8. sandbox_check is private API. */
#include <stdio.h>
#include <unistd.h>
#include <string.h>
#include <fcntl.h>
#include <errno.h>
int sandbox_check(pid_t pid, const char *operation, int type, ...);
#define NO_REPORT 0x40000000
enum { F_NONE = 0, F_PATH = 1, F_GLOBAL_NAME = 2 };
static const char *v(int r) { return r == 1 ? "denied" : r == 0 ? "allowed" : "error"; }
int main(int argc, char **argv) {
  pid_t p = getpid(); int bad = 0;
  int sb = sandbox_check(p, NULL, F_NONE);
  printf("sandboxed: %s\n", sb == 1 ? "yes" : "no"); bad |= sb != 1;
  for (int i = 1; i < argc; i++) {
    int r = sandbox_check(p, "file-read-data", F_PATH | NO_REPORT, argv[i]);
    int fd = open(argv[i], O_RDONLY); int e = errno; if (fd >= 0) close(fd);
    const char *b = strrchr(argv[i], '/');
    printf("canary %s: check %s, open %s\n", b ? b + 1 : argv[i], v(r), fd >= 0 ? "READ" : strerror(e));
    bad |= r != 1 || fd >= 0;
  }
  const char *mach[] = {"com.apple.coreservices.launchservicesd", "com.apple.windowserver.active",
                        "com.apple.pasteboard.1", "com.apple.secd", "com.apple.SecurityServer", "com.apple.trustd"};
  for (unsigned i = 0; i < sizeof mach / sizeof *mach; i++)
    printf("mach-lookup %s: %s\n", mach[i], v(sandbox_check(p, "mach-lookup", F_GLOBAL_NAME | NO_REPORT, mach[i])));
  int ls = sandbox_check(p, "lsopen", F_NONE | NO_REPORT);
  printf("lsopen: %s\n", v(ls)); bad |= ls != 1;
  printf("verdict: %s\n", bad ? "FAIL" : "ok");
  return bad;
}
