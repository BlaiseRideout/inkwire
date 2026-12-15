package io.github.blaiserideout.inkwire

import android.os.ParcelFileDescriptor
import android.util.Log
import java.io.FileInputStream
import java.io.InputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Shizuku user service: runs as the shell user, which may read /dev/input/event*, and
 * streams the touchscreen's multitouch contacts to the app (see [RawTouch]).
 *
 * Why: some tablets (Wacom's MovinkPad) turn touch off for apps while the pen hovers, but
 * the kernel still reports it. Reading the node directly gets every contact; the app then
 * does all palm rejection itself.
 *
 * Reads only; Android keeps getting the same events.
 */
class RawTouchService(
    /**
     * Null as a Shizuku user service (this process runs as the shell user). Set when the
     * app runs this class in its own process because the user service can't start: nodes
     * are then read and commands run through Shizuku shell processes (see [RawTouch]).
     */
    private val shell: Shell? = null,
) : IRawTouchService.Stub() {
    /** Node and command access for the in-app fallback (see [RawTouch]). */
    interface Shell {
        /** A stream of the node's raw bytes; closing it ends the reader process. */
        fun open(path: String): InputStream
        /** Runs a command, returning its output (stderr included). */
        fun run(vararg cmd: String): String
    }

    private val readers = ArrayList<Thread>()
    private val streams = ArrayList<InputStream>()
    @Volatile private var running = false
    private var penReader: Thread? = null
    private var penStream: InputStream? = null
    @Volatile private var penRunning = false

    override fun destroy() {
        stop()
        stopPen()
        stopGrab()
        if (shell == null) System.exit(0)  // never in the app's own process
    }

    private fun open(path: String): InputStream = shell?.open(path) ?: FileInputStream(path)

    private fun run(vararg cmd: String): String {
        shell?.let { return it.run(*cmd) }
        val p = ProcessBuilder(*cmd).redirectErrorStream(true).start()
        val out = p.inputStream.bufferedReader().readText()
        p.waitFor()
        return out
    }

    /** struct input_event is 24 bytes for a 64-bit reader (the shell's own tools are). */
    private val is64 = if (shell != null) android.os.Build.SUPPORTED_64_BIT_ABIS.isNotEmpty()
        else android.os.Process.is64Bit()

    private fun devices(): Pair<List<EvdevInfo.Device>, String> {
        val text = try {
            run("getevent", "-p")
        } catch (e: Exception) {
            return emptyList<EvdevInfo.Device>() to "can't run getevent: ${e.message}"
        }
        return EvdevInfo.parse(text) to ""
    }

    override fun dumpInput(): String = try {
        run("dumpsys", "input")
    } catch (e: Exception) {
        "can't run dumpsys input: ${e.message}"
    }

    @Synchronized
    override fun startPen(listener: IRawTouchListener): String {
        stopPen()
        val (all, err) = devices()
        if (err.isNotEmpty()) return err
        val dev = all.firstOrNull { it.isPen } ?: return "no pen digitizer found in /dev/input"
        val input = try { open(dev.path) } catch (e: Exception) { return "can't open ${dev.path}: ${e.message}" }
        penStream = input
        penRunning = true
        Log.i(TAG, "reading pen ${dev.path} (${dev.name})")
        listener.onPenDevice(dev.name, dev.penAxes().pack())
        penReader = Thread({ penLoop(dev, input, listener) }, "inkwire-raw-pen").apply {
            priority = Thread.MAX_PRIORITY
            start()
        }
        return ""
    }

    @Synchronized
    override fun stopPen() {
        penRunning = false
        try { penStream?.close() } catch (_: Exception) {}
        penStream = null
        penReader?.join(500)
        penReader = null
    }

    private fun penLoop(dev: EvdevInfo.Device, input: InputStream, l: IRawTouchListener) {
        val size = if (is64) 24 else 16
        val buf = ByteArray(size * 64)
        val bb = ByteBuffer.wrap(buf).order(ByteOrder.nativeOrder())
        val v = IntArray(RawPenFrame.INTS)
        var dropped = false
        var filled = 0
        try {
            while (penRunning) {
                val n = input.read(buf, filled, buf.size - filled)
                if (n <= 0) break
                filled += n
                var off = 0
                while (filled - off >= size) {
                    val sec = if (is64) bb.getLong(off) else bb.getInt(off).toLong()
                    val usec = if (is64) bb.getLong(off + 8) else bb.getInt(off + 4).toLong()
                    val p = off + (if (is64) 16 else 8)
                    val type = bb.getShort(p).toInt() and 0xffff
                    val code = bb.getShort(p + 2).toInt() and 0xffff
                    val value = bb.getInt(p + 4)
                    off += size
                    when (type) {
                        EvdevInfo.EV_SYN -> when (code) {
                            EvdevInfo.SYN_DROPPED -> dropped = true
                            EvdevInfo.SYN_REPORT -> {
                                if (!dropped) {
                                    val realMinusMonoUs = System.currentTimeMillis() * 1000 - System.nanoTime() / 1000
                                    try {
                                        l.onPen(sec * 1_000_000 + usec - realMinusMonoUs, v.copyOf())
                                    } catch (e: Exception) {
                                        penRunning = false
                                    }
                                }
                                dropped = false
                            }
                        }
                        EvdevInfo.EV_KEY -> when (code) {
                            EvdevInfo.BTN_TOUCH -> v[RawPenFrame.TOUCHING] = if (value != 0) 1 else 0
                            EvdevInfo.BTN_TOOL_PEN -> {
                                v[RawPenFrame.IN_RANGE] = if (value != 0) 1 else 0
                                if (value != 0) v[RawPenFrame.ERASER] = 0
                            }
                            EvdevInfo.BTN_TOOL_RUBBER -> {
                                v[RawPenFrame.IN_RANGE] = if (value != 0) 1 else 0
                                v[RawPenFrame.ERASER] = if (value != 0) 1 else 0
                            }
                        }
                        EvdevInfo.EV_ABS -> when (code) {
                            EvdevInfo.ABS_X -> v[RawPenFrame.X] = value
                            EvdevInfo.ABS_Y -> v[RawPenFrame.Y] = value
                            EvdevInfo.ABS_PRESSURE -> v[RawPenFrame.PRESSURE] = value
                            EvdevInfo.ABS_TILT_X -> v[RawPenFrame.TILT_X] = value
                            EvdevInfo.ABS_TILT_Y -> v[RawPenFrame.TILT_Y] = value
                        }
                    }
                }
                System.arraycopy(buf, off, buf, 0, filled - off)
                filled -= off
            }
        } catch (e: Exception) {
            if (penRunning) Log.w(TAG, "reading ${dev.path}", e)
        }
        if (penRunning) try { l.onError("stopped reading ${dev.path}") } catch (_: Exception) {}
    }

    @Synchronized
    override fun start(listener: IRawTouchListener): String {
        stop()
        val (all, err) = devices()
        if (err.isNotEmpty()) return err
        val touch = all.filter { it.isTouchscreen }
        if (touch.isEmpty()) return "no touchscreen found in /dev/input"
        running = true
        for ((i, dev) in touch.withIndex()) {
            val input = try {
                open(dev.path)
            } catch (e: Exception) {
                running = false
                closeAll()
                return "can't open ${dev.path}: ${e.message}"
            }
            streams += input
            Log.i(TAG, "reading ${dev.path} (${dev.name})")
            listener.onDevice(i, dev.name, dev.axes().pack())
            readers += Thread({ readLoop(i, dev, input, listener) }, "inkwire-raw-$i").apply {
                priority = Thread.MAX_PRIORITY
                start()
            }
        }
        return ""
    }

    @Synchronized
    override fun stop() {
        running = false
        closeAll()
        readers.forEach { it.join(500) }
        readers.clear()
    }

    private fun closeAll() {
        streams.forEach { try { it.close() } catch (_: Exception) {} }
        streams.clear()
    }

    private class Slot {
        var id = -1        // tracking id, -1 = no contact
        var liftedId = -1  // id that lifted since the last report
        var x = 0; var y = 0; var major = 0; var minor = 0; var pressure = 0; var tool = 0
    }

    private fun readLoop(index: Int, dev: EvdevInfo.Device, input: InputStream, l: IRawTouchListener) {
        // struct input_event: timeval (2 longs on 64-bit), u16 type, u16 code, s32 value.
        val size = if (is64) 24 else 16
        val buf = ByteArray(size * 64)
        val bb = ByteBuffer.wrap(buf).order(ByteOrder.nativeOrder())
        val slots = Array((dev.abs[EvdevInfo.ABS_MT_SLOT]?.max ?: 9) + 1) { Slot() }
        var cur = 0
        var dropped = false
        var filled = 0
        try {
            while (running) {
                val n = input.read(buf, filled, buf.size - filled)
                if (n <= 0) break
                filled += n
                var off = 0
                while (filled - off >= size) {
                    val sec = if (is64) bb.getLong(off) else bb.getInt(off).toLong()
                    val usec = if (is64) bb.getLong(off + 8) else bb.getInt(off + 4).toLong()
                    val p = off + (if (is64) 16 else 8)
                    val type = bb.getShort(p).toInt() and 0xffff
                    val code = bb.getShort(p + 2).toInt() and 0xffff
                    val value = bb.getInt(p + 4)
                    off += size
                    when (type) {
                        EvdevInfo.EV_SYN -> when (code) {
                            EvdevInfo.SYN_DROPPED -> dropped = true
                            EvdevInfo.SYN_REPORT -> {
                                if (dropped) {
                                    // Lost events: lift everything and start over.
                                    for (s in slots) if (s.id >= 0) { s.liftedId = s.id; s.id = -1 }
                                    dropped = false
                                }
                                report(index, sec * 1_000_000 + usec, slots, l)
                            }
                        }
                        EvdevInfo.EV_ABS -> if (!dropped) {
                            if (code == EvdevInfo.ABS_MT_SLOT) {
                                cur = value
                            } else if (cur in slots.indices) {
                                val s = slots[cur]
                                when (code) {
                                    EvdevInfo.ABS_MT_TRACKING_ID -> {
                                        if (value < 0) {
                                            if (s.id >= 0) s.liftedId = s.id
                                            s.id = -1
                                        } else {
                                            if (s.id >= 0 && s.id != value) s.liftedId = s.id
                                            s.id = value
                                            s.tool = 0
                                        }
                                    }
                                    EvdevInfo.ABS_MT_POSITION_X -> s.x = value
                                    EvdevInfo.ABS_MT_POSITION_Y -> s.y = value
                                    EvdevInfo.ABS_MT_TOUCH_MAJOR -> s.major = value
                                    EvdevInfo.ABS_MT_TOUCH_MINOR -> s.minor = value
                                    EvdevInfo.ABS_MT_PRESSURE -> s.pressure = value
                                    EvdevInfo.ABS_MT_TOOL_TYPE -> s.tool = value
                                }
                            }
                        }
                    }
                }
                System.arraycopy(buf, off, buf, 0, filled - off)
                filled -= off
            }
        } catch (e: Exception) {
            if (running) Log.w(TAG, "reading ${dev.path}", e)
        }
        if (running) try { l.onError("stopped reading ${dev.path}") } catch (_: Exception) {}
    }

    private fun report(index: Int, tUs: Long, slots: Array<Slot>, l: IRawTouchListener) {
        var n = 0
        for (s in slots) {
            if (s.id >= 0) n++
            if (s.liftedId >= 0) n++
        }
        if (n == 0) return
        val k = RawTouchFrame.INTS_PER_CONTACT
        val a = IntArray(n * k)
        var i = 0
        for (s in slots) {
            if (s.liftedId >= 0) {
                a[i + RawTouchFrame.ID] = s.liftedId
                a[i + RawTouchFrame.DOWN] = 0
                a[i + RawTouchFrame.X] = s.x; a[i + RawTouchFrame.Y] = s.y
                a[i + RawTouchFrame.TOOL] = s.tool
                i += k
                s.liftedId = -1
            }
            if (s.id >= 0) {
                a[i + RawTouchFrame.ID] = s.id
                a[i + RawTouchFrame.DOWN] = 1
                a[i + RawTouchFrame.X] = s.x; a[i + RawTouchFrame.Y] = s.y
                a[i + RawTouchFrame.MAJOR] = s.major; a[i + RawTouchFrame.MINOR] = s.minor
                a[i + RawTouchFrame.PRESSURE] = s.pressure; a[i + RawTouchFrame.TOOL] = s.tool
                i += k
            }
        }
        // Our fd reports CLOCK_REALTIME (Android sets CLOCK_MONOTONIC only on its own fds);
        // the app and the host work in the monotonic clock of System.nanoTime().
        val realMinusMonoUs = System.currentTimeMillis() * 1000 - System.nanoTime() / 1000
        try {
            l.onFrame(index, tUs - realMinusMonoUs, a)
        } catch (e: Exception) {
            running = false  // the app went away
        }
    }

    // ---------------- keyboard and mouse grab ----------------

    private class Grabbed(val id: Int, val path: String, val name: String, val pfd: ParcelFileDescriptor) {
        var thread: Thread? = null
    }

    private val grabbed = HashMap<String, Grabbed>()
    /** Nodes looked at and passed over (not external, not a keyboard or mouse, or failed). */
    private val skipped = HashSet<String>()
    @Volatile private var grabbing = false
    private var grabListener: IRawTouchListener? = null
    private var scanner: Thread? = null
    private var nextGrabId = 1

    @Synchronized
    override fun startGrab(listener: IRawTouchListener): String {
        // EVIOCGRAB needs the node open in this process; a shell reader can't grab.
        if (shell != null) return "needs Shizuku's helper service, which couldn't start"
        stopGrab()
        val err = EvdevGrab.load()
        if (err.isNotEmpty()) return err
        grabListener = listener
        grabbing = true
        skipped.clear()
        // Keyboards and mice come and go (Bluetooth sleeps): look for new nodes every second.
        scanner = Thread({
            while (grabbing) {
                try { scanGrab() } catch (e: Exception) { Log.w(TAG, "scanning for keyboards", e) }
                try { Thread.sleep(1000) } catch (_: InterruptedException) { break }
            }
        }, "inkwire-grab-scan").apply { start() }
        return ""
    }

    @Synchronized
    override fun stopGrab() {
        grabbing = false
        scanner?.interrupt()
        scanner = null
        val all = grabbed.values.toList()
        grabbed.clear()
        // Closing the node ends the grab: Android gets the device back.
        for (g in all) try { g.pfd.close() } catch (_: Exception) {}
        for (g in all) g.thread?.join(500)
        grabListener = null
    }

    @Synchronized
    private fun scanGrab() {
        if (!grabbing) return
        val l = grabListener ?: return
        val nodes = java.io.File("/dev/input").list()?.filter { it.startsWith("event") }?.map { "/dev/input/$it" } ?: return
        skipped.retainAll(nodes.toSet())
        for (path in nodes) {
            if (path in grabbed || path in skipped) continue
            skipped += path  // until it goes away; a grab that ends later re-adds it below
            val dev = try {
                val p = ProcessBuilder("getevent", "-p", path).redirectErrorStream(true).start()
                val out = p.inputStream.bufferedReader().readText()
                p.waitFor()
                EvdevInfo.parse(out).firstOrNull()
            } catch (_: Exception) { null } ?: continue
            val bus = if (dev.bus >= 0) dev.bus else try {
                java.io.File("/sys/class/input/${path.substringAfterLast('/')}/device/id/bustype").readText().trim().toInt(16)
            } catch (_: Exception) { -1 }
            // Only what the user plugged in or paired: the tablet's own keys stay Android's.
            if (bus != EvdevInfo.BUS_USB && bus != EvdevInfo.BUS_BLUETOOTH) continue
            if (!dev.isKeyboardOrMouse) continue
            val pfd = try {
                ParcelFileDescriptor.open(java.io.File(path), ParcelFileDescriptor.MODE_READ_ONLY)
            } catch (e: Exception) {
                Log.w(TAG, "can't open $path: ${e.message}")
                continue
            }
            val err = EvdevGrab.grab(pfd.fd)
            if (err != 0) {
                Log.w(TAG, "can't grab $path (${dev.name}): errno $err")
                pfd.close()
                continue
            }
            skipped -= path
            val g = Grabbed(nextGrabId++, path, dev.name, pfd)
            grabbed[path] = g
            Log.i(TAG, "grabbed $path (${dev.name})")
            try { l.onGrabDevice(g.id, g.name, true) } catch (_: Exception) {}
            g.thread = Thread({ grabLoop(g, l) }, "inkwire-grab-${g.id}").apply {
                priority = Thread.MAX_PRIORITY
                start()
            }
        }
    }

    private fun grabLoop(g: Grabbed, l: IRawTouchListener) {
        val is64 = android.os.Process.is64Bit()
        val size = if (is64) 24 else 16
        val buf = ByteArray(size * 64)
        val bb = ByteBuffer.wrap(buf).order(ByteOrder.nativeOrder())
        val report = ArrayList<Int>(48)
        var dropped = false
        var filled = 0
        val input = FileInputStream(g.pfd.fileDescriptor)
        try {
            while (grabbing) {
                val n = input.read(buf, filled, buf.size - filled)
                if (n <= 0) break
                filled += n
                var off = 0
                while (filled - off >= size) {
                    val sec = if (is64) bb.getLong(off) else bb.getInt(off).toLong()
                    val usec = if (is64) bb.getLong(off + 8) else bb.getInt(off + 4).toLong()
                    val p = off + (if (is64) 16 else 8)
                    val type = bb.getShort(p).toInt() and 0xffff
                    val code = bb.getShort(p + 2).toInt() and 0xffff
                    val value = bb.getInt(p + 4)
                    off += size
                    if (type == EvdevInfo.EV_SYN) {
                        when (code) {
                            EvdevInfo.SYN_DROPPED -> { dropped = true; report.clear() }
                            EvdevInfo.SYN_REPORT -> {
                                // After a drop the next report is incomplete: skip it.
                                if (!dropped && report.isNotEmpty()) {
                                    val realMinusMonoUs = System.currentTimeMillis() * 1000 - System.nanoTime() / 1000
                                    l.onEvdev(g.id, sec * 1_000_000 + usec - realMinusMonoUs, report.toIntArray())
                                }
                                dropped = false
                                report.clear()
                            }
                        }
                    } else if (!dropped && (type == EvdevInfo.EV_KEY || type == EvdevInfo.EV_REL)) {
                        report += type; report += code; report += value
                    }
                }
                System.arraycopy(buf, off, buf, 0, filled - off)
                filled -= off
            }
        } catch (e: android.os.RemoteException) {
            // The app went away: let everything go back to Android.
            Thread { stopGrab() }.start()
            return
        } catch (e: Exception) {
            if (grabbing) Log.i(TAG, "${g.path} (${g.name}) went away: ${e.message}")
        }
        synchronized(this) {
            if (grabbed[g.path] === g) grabbed.remove(g.path)
        }
        try { g.pfd.close() } catch (_: Exception) {}
        try { l.onGrabDevice(g.id, g.name, false) } catch (_: Exception) {}
    }

    companion object { private const val TAG = "inkwire-raw" }
}
