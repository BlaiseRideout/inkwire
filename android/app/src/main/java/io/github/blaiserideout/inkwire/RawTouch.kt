package io.github.blaiserideout.inkwire

import android.content.ComponentName
import android.content.Context
import android.content.ServiceConnection
import android.content.pm.PackageManager
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.util.Log
import java.io.FilterInputStream
import java.io.InputStream
import rikka.shizuku.Shizuku

/**
 * Optional "raw touch" mode: reads the touchscreen's /dev/input node through a Shizuku user
 * service ([RawTouchService]) instead of Android's touch events, which some tablets drop
 * while the pen hovers. Inkwire then does all palm rejection itself.
 *
 * Shizuku 13.6 can't start user services on some MediaTek tablets (the MovinkPad among them:
 * Android's LoadedApk.makeApplicationInner throws in the helper process). When the helper
 * doesn't connect, [RawTouchService] runs in this process instead and reads the nodes
 * through Shizuku shell processes (`cat /dev/input/eventN`); only the keyboard and mouse
 * grab, which needs the node open in the helper, is then unavailable.
 *
 * Contacts arrive on the main thread via [onFrame] with positions in device units; [onDevice]
 * gives each touchscreen's ranges. [onState] reports progress and problems in words.
 */
class RawTouch(
    private val context: Context,
    private val onDevice: (index: Int, name: String, axes: EvdevInfo.TouchAxes) -> Unit,
    private val onFrame: (index: Int, timeUs: Long, contacts: IntArray) -> Unit,
    private val onState: (running: Boolean, message: String) -> Unit,
) {
    private val main = Handler(Looper.getMainLooper())
    private var wanted = false
    /** Pen digitizer stream (calibration only): see [setPenListener]. */
    private var penWanted = false
    private var penAxes: EvdevInfo.PenAxes? = null
    private var onPenDevice: ((EvdevInfo.PenAxes) -> Unit)? = null
    private var onPen: ((timeUs: Long, sample: IntArray) -> Unit)? = null
    private var onPenState: ((String) -> Unit)? = null
    /** Keyboard and mouse grab: see [setGrab]. */
    private var grabWanted = false
    private var onGrabDevice: ((id: Int, name: String, attached: Boolean) -> Unit)? = null
    private var onGrabEvents: ((id: Int, timeUs: Long, events: IntArray) -> Unit)? = null
    private var onGrabState: ((String) -> Unit)? = null
    private var service: IRawTouchService? = null
    private var bound = false
    /** The in-app shell-backed service, when Shizuku's helper couldn't start. */
    private var fallback: RawTouchService? = null
    /**
     * Shizuku's helper couldn't start (the Shizuku 13.6 bug), so the keyboard and mouse grab
     * can't work. Stays set until the helper does connect. [onHelperBroken] hears changes.
     */
    var helperBroken = false
        private set
    var onHelperBroken: ((Boolean) -> Unit)? = null
    private val helperTimeout = Runnable {
        if (service == null && (wanted || penWanted || grabWanted)) {
            startFallback("Shizuku's helper didn't start within ${HELPER_TIMEOUT_MS / 1000} s")
        }
    }

    private val args by lazy {
        Shizuku.UserServiceArgs(ComponentName(context.packageName, RawTouchService::class.java.name))
            .daemon(false)
            .processNameSuffix("rawtouch")
            .debuggable(false)
            // A new install must replace a helper still running from an older build (its
            // binder is stale and its interface may differ), so the version changes with
            // every install.
            .version(serviceVersion())
    }

    private val listener = object : IRawTouchListener.Stub() {
        override fun onDevice(index: Int, name: String, axes: IntArray) {
            val a = EvdevInfo.TouchAxes.unpack(axes) ?: return
            Log.i(TAG, "raw touch: $name $a")
            main.post { this@RawTouch.onDevice(index, name, a) }
        }
        override fun onFrame(index: Int, timeUs: Long, contacts: IntArray) {
            main.post { if (wanted) this@RawTouch.onFrame(index, timeUs, contacts) }
        }
        override fun onPenDevice(name: String, axes: IntArray) {
            val a = EvdevInfo.PenAxes.unpack(axes) ?: return
            Log.i(TAG, "raw pen: $name $a")
            main.post { penAxes = a; if (penWanted) this@RawTouch.onPenDevice?.invoke(a) }
        }
        override fun onPen(timeUs: Long, sample: IntArray) {
            main.post { if (penWanted) this@RawTouch.onPen?.invoke(timeUs, sample) }
        }
        override fun onError(message: String) {
            main.post {
                if (wanted) onState(false, message)
                if (penWanted) onPenState?.invoke(message)
            }
        }
        override fun onGrabDevice(id: Int, name: String, attached: Boolean) {
            Log.i(TAG, "keyboard/mouse ${if (attached) "grabbed" else "let go"}: $name")
            main.post { if (grabWanted || !attached) this@RawTouch.onGrabDevice?.invoke(id, name, attached) }
        }
        override fun onEvdev(id: Int, timeUs: Long, events: IntArray) {
            main.post { if (grabWanted) onGrabEvents?.invoke(id, timeUs, events) }
        }
    }

    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName?, binder: IBinder?) {
            main.removeCallbacks(helperTimeout)
            if (binder == null || !binder.pingBinder()) {
                startFallback("Shizuku's helper connected with a dead binder")
                return
            }
            // The real helper came up after all: it replaces the shell fallback.
            fallback?.let { f ->
                if (binder !== f.asBinder()) { stopService(f); fallback = null }
            }
            use(IRawTouchService.Stub.asInterface(binder))
            setHelperBroken(false)
        }
        override fun onServiceDisconnected(name: ComponentName?) {
            service = null
            if (wanted) onState(false, "Shizuku service stopped")
            if (penWanted) onPenState?.invoke("Shizuku service stopped")
            if (grabWanted) onGrabState?.invoke("Shizuku service stopped")
        }
    }

    private val permissionResult = Shizuku.OnRequestPermissionResultListener { code, result ->
        if (code == PERMISSION_REQUEST && (wanted || penWanted || grabWanted)) {
            if (result == PackageManager.PERMISSION_GRANTED) bind()
            else report(false, "Shizuku permission denied")
        }
    }
    private val binderReceived = Shizuku.OnBinderReceivedListener {
        main.post { if ((wanted || penWanted || grabWanted) && !bound) start() }
    }

    private fun report(running: Boolean, message: String) {
        if (wanted) onState(running, message)
        if (penWanted) onPenState?.invoke(message)
        if (grabWanted) onGrabState?.invoke(message)
    }

    private fun use(s: IRawTouchService) {
        service = s
        if (penWanted) startPenOn(s)
        if (grabWanted) startGrabOn(s)
        if (!wanted) return
        val err = try { s.start(listener) } catch (e: Exception) { e.message ?: "service failed" }
        when {
            err.isNotEmpty() -> onState(false, err)
            fallback != null -> onState(true, DEGRADED)
            else -> onState(true, "Reading the touchscreen directly")
        }
    }

    /** Shizuku's helper can't start: run the service here on Shizuku shell processes. */
    private fun startFallback(why: String) {
        if (fallback != null) return
        Log.w(TAG, "$why; reading input through Shizuku shell processes instead")
        val f = RawTouchService(ShizukuShell)
        fallback = f
        use(f)
        setHelperBroken(true)
    }

    private fun setHelperBroken(broken: Boolean) {
        if (broken == helperBroken) return
        helperBroken = broken
        onHelperBroken?.invoke(broken)
    }

    private fun stopService(s: IRawTouchService) {
        try { s.stop() } catch (_: Exception) {}
        try { s.stopPen() } catch (_: Exception) {}
        try { s.stopGrab() } catch (_: Exception) {}
    }

    private fun startGrabOn(s: IRawTouchService) {
        val err = try { s.startGrab(listener) } catch (e: Exception) { e.message ?: "service failed" }
        onGrabState?.invoke(err)
    }

    /**
     * Grabs every Bluetooth or USB keyboard and mouse (now and as they connect) so their
     * events reach only Inkwire, or lets them go with on = false. Independent of
     * [setEnabled]. [onStateMsg] gets "" once running, else what's wrong. Main thread.
     */
    fun setGrab(
        on: Boolean,
        onDevice: ((id: Int, name: String, attached: Boolean) -> Unit)? = null,
        onEvents: ((id: Int, timeUs: Long, events: IntArray) -> Unit)? = null,
        onStateMsg: ((String) -> Unit)? = null,
    ) {
        if (on) { onGrabDevice = onDevice; onGrabEvents = onEvents; onGrabState = onStateMsg }
        if (on == grabWanted) return
        grabWanted = on
        if (on) {
            val s = service
            if (s != null) startGrabOn(s) else start()
        } else {
            try { service?.stopGrab() } catch (_: Exception) {}
            if (!wanted && !penWanted) stop()
        }
    }

    private fun startPenOn(s: IRawTouchService) {
        val err = try { s.startPen(listener) } catch (e: Exception) { e.message ?: "service failed" }
        onPenState?.invoke(if (err.isEmpty()) "" else err)
    }

    /**
     * Also streams the pen digitizer's raw samples (for calibration), or stops that with null
     * callbacks. Independent of [setEnabled]. Main thread.
     */
    fun setPenListener(
        onDevice: ((EvdevInfo.PenAxes) -> Unit)?,
        onSample: ((timeUs: Long, sample: IntArray) -> Unit)?,
        onStateMsg: ((String) -> Unit)?,
    ) {
        val on = onSample != null
        onPenDevice = onDevice; onPen = onSample; onPenState = onStateMsg
        if (on == penWanted) return
        penWanted = on
        if (on) {
            val s = service
            if (s != null) startPenOn(s) else start()
        } else {
            try { service?.stopPen() } catch (_: Exception) {}
            if (!wanted && !grabWanted) stop()
        }
    }

    private fun serviceVersion(): Int = try {
        @Suppress("DEPRECATION")
        val t = context.packageManager.getPackageInfo(context.packageName, 0).lastUpdateTime
        ((t / 1000) and 0x7fffffff).toInt()
    } catch (_: Exception) {
        SERVICE_VERSION
    }

    /** `dumpsys input` through the shell service, or null without Shizuku. Blocks briefly. */
    fun dumpInput(): String? = try { service?.dumpInput() } catch (_: Exception) { null }

    init {
        Shizuku.addRequestPermissionResultListener(permissionResult)
        Shizuku.addBinderReceivedListenerSticky(binderReceived)
    }

    /** Starts (asking Shizuku for permission if needed) or stops raw touch. Main thread. */
    fun setEnabled(on: Boolean) {
        if (on == wanted) return
        wanted = on
        if (on) start()
        else if (penWanted || grabWanted) {
            try { service?.stop() } catch (_: Exception) {}
            onState(false, "")
        } else stop()
    }

    val running: Boolean get() = wanted && service != null

    private fun start() {
        if (!Shizuku.pingBinder()) {
            report(false, "Shizuku isn't running: install and start it first")
            return
        }
        if (Shizuku.isPreV11()) {
            report(false, "Shizuku is too old")
            return
        }
        if (Shizuku.checkSelfPermission() != PackageManager.PERMISSION_GRANTED) {
            report(false, "Waiting for Shizuku permission…")
            Shizuku.requestPermission(PERMISSION_REQUEST)
            return
        }
        bind()
    }

    private fun bind() {
        val s = service
        if (s != null) {
            connection.onServiceConnected(null, s.asBinder())
            return
        }
        try {
            Shizuku.bindUserService(args, connection)
            bound = true
            // On some tablets the helper crashes as it starts and Shizuku never calls back.
            main.removeCallbacks(helperTimeout)
            main.postDelayed(helperTimeout, HELPER_TIMEOUT_MS)
        } catch (e: Exception) {
            startFallback("can't start Shizuku's helper (${e.message})")
        }
    }

    private fun stop() {
        main.removeCallbacks(helperTimeout)
        service?.let { stopService(it) }
        fallback = null
        if (bound) {
            try { Shizuku.unbindUserService(args, connection, true) } catch (_: Exception) {}
            bound = false
        }
        service = null
        onState(false, "")
    }

    fun destroy() {
        wanted = false
        penWanted = false
        grabWanted = false
        stop()
        Shizuku.removeRequestPermissionResultListener(permissionResult)
        Shizuku.removeBinderReceivedListener(binderReceived)
    }

    companion object {
        private const val TAG = "inkwire"
        private const val PERMISSION_REQUEST = 4711
        private const val SERVICE_VERSION = 3
        private const val HELPER_TIMEOUT_MS = 5000L
        private const val DEGRADED = "Reading the touchscreen through a Shizuku shell (Shizuku 13.6 bug)"
    }

    /** Shizuku shell processes (Shizuku.newProcess, private since API 13: by reflection). */
    private object ShizukuShell : RawTouchService.Shell {
        private val newProcess by lazy {
            Shizuku::class.java.getDeclaredMethod(
                "newProcess", Array<String>::class.java, Array<String>::class.java, String::class.java,
            ).apply { isAccessible = true }
        }

        private fun start(cmd: Array<String>): Process = newProcess.invoke(null, cmd, null, null) as Process

        override fun open(path: String): InputStream {
            val p = start(arrayOf("cat", path))
            return object : FilterInputStream(p.inputStream) {
                override fun close() {
                    try { p.destroy() } finally { super.close() }
                }
            }
        }

        override fun run(vararg cmd: String): String {
            val p = start(arrayOf(*cmd))
            val out = p.inputStream.bufferedReader().readText()
            p.waitFor()
            return out
        }
    }
}
