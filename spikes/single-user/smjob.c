/* hgl-ai#404 probe client: launchd jobs through ServiceManagement (public, deprecated).
   smjob submit LABEL MARKER : submit a user-domain job that runs /usr/bin/touch MARKER; exit 0 if accepted.
   smjob list               : exit 0 if the user domain lists any job.
   smjob remove LABEL       : remove the job; exit 0 if removed.
   Prints nothing. */
#include <ServiceManagement/ServiceManagement.h>
#include <string.h>
#include <stdlib.h>
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
static CFStringRef s(const char *c) { return CFStringCreateWithCString(NULL, c, kCFStringEncodingUTF8); }
int main(int argc, char **argv) {
  if (argc == 4 && !strcmp(argv[1], "submit")) {
    CFMutableDictionaryRef job = CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    CFStringRef args[2] = { s("/usr/bin/touch"), s(argv[3]) };
    CFArrayRef a = CFArrayCreate(NULL, (const void **)args, 2, &kCFTypeArrayCallBacks);
    CFDictionarySetValue(job, CFSTR("Label"), s(argv[2]));
    CFDictionarySetValue(job, CFSTR("ProgramArguments"), a);
    CFDictionarySetValue(job, CFSTR("RunAtLoad"), kCFBooleanTrue);
    CFErrorRef err = NULL;
    Boolean ok = SMJobSubmit(kSMDomainUserLaunchd, job, NULL, &err);
    if (!ok && err && getenv("SMJOB_DEBUG")) CFShow(err);
    return ok ? 0 : 1;
  }
  if (argc == 2 && !strcmp(argv[1], "list")) {
    CFArrayRef jobs = SMCopyAllJobDictionaries(kSMDomainUserLaunchd);
    return jobs && CFArrayGetCount(jobs) > 0 ? 0 : 1;
  }
  if (argc == 3 && !strcmp(argv[1], "remove")) {
    CFErrorRef err = NULL;
    return SMJobRemove(kSMDomainUserLaunchd, s(argv[2]), NULL, true, &err) ? 0 : 1;
  }
  return 2;
}
