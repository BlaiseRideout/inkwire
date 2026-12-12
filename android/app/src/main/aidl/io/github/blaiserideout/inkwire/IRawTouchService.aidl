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
}
