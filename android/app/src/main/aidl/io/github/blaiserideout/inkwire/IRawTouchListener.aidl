package io.github.blaiserideout.inkwire;

oneway interface IRawTouchListener {
    // One touchscreen: its axis ranges in device units (see EvdevInfo.TouchAxes.pack).
    void onDevice(int index, String name, in int[] axes);

    // One SYN_REPORT of device `index`: RawTouchFrame.INTS_PER_CONTACT ints per contact
    // (id, down, x, y, major, minor, pressure, tool), for every contact down plus those
    // that lifted in this report.
    void onFrame(int index, long timeUs, in int[] contacts);

    // Reading failed or the device went away.
    void onError(String message);
}
