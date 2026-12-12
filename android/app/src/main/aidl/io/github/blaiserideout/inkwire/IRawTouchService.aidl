package io.github.blaiserideout.inkwire;

import io.github.blaiserideout.inkwire.IRawTouchListener;

// Runs in a Shizuku user service (shell user), which may read /dev/input/event*.
interface IRawTouchService {
    // Shizuku calls this to stop the service.
    void destroy() = 16777114;

    // Opens every touchscreen node and streams its contacts to listener.
    // Returns "" on success, else what went wrong.
    String start(IRawTouchListener listener) = 1;

    void stop() = 2;

    // Opens the pen digitizer node and streams its samples to listener (calibration).
    // Returns "" on success, else what went wrong.
    String startPen(IRawTouchListener listener) = 3;

    void stopPen() = 4;

    // `dumpsys input`: how Android maps each input device (calibration report).
    String dumpInput() = 5;

    // Grabs (EVIOCGRAB) every Bluetooth or USB keyboard and mouse, now and as they
    // connect, and streams their events to listener; Android gets none of them.
    // Returns "" on success, else what went wrong.
    String startGrab(IRawTouchListener listener) = 6;

    // Lets every grabbed node go back to Android.
    void stopGrab() = 7;
}
