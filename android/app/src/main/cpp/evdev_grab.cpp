// Tiny helper for the Shizuku shell service (RawTouchService): EVIOCGRAB on a
// keyboard or mouse node, so its events reach only Inkwire and not Android.
// Kept apart from libinkwire so the shell process loads nothing else.
#include <cerrno>
#include <jni.h>
#include <linux/input.h>
#include <sys/ioctl.h>

extern "C" JNIEXPORT jint JNICALL
Java_io_github_blaiserideout_inkwire_EvdevGrab_grab(JNIEnv *, jclass, jint fd) {
    // Closing the fd releases the grab.
    return ioctl(fd, EVIOCGRAB, 1) == 0 ? 0 : errno;
}
