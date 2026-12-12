package io.github.blaiserideout.inkwire;

oneway interface IRawTouchListener {
    // One touchscreen: its axis ranges in device units (see EvdevInfo.TouchAxes.pack).
    void onDevice(int index, String name, in int[] axes);

    // One SYN_REPORT of device `index`: RawTouchFrame.INTS_PER_CONTACT ints per contact
    // (id, down, x, y, major, minor, pressure, tool), for every contact down plus those
    // that lifted in this report.
    void onFrame(int index, long timeUs, in int[] contacts);

    // The pen digitizer (startPen): its ranges (see EvdevInfo.PenAxes.pack).
    void onPenDevice(String name, in int[] axes);

    // One SYN_REPORT of the pen digitizer: RawPenFrame.INTS ints.
    void onPen(long timeUs, in int[] sample);

    // Reading failed or the device went away.
    void onError(String message);

    // startGrab: a keyboard or mouse node was grabbed (attached) or let go.
    void onGrabDevice(int id, String name, boolean attached);

    // One SYN_REPORT of grabbed node `id`: (type, code, value) triples.
    void onEvdev(int id, long timeUs, in int[] events);
}
