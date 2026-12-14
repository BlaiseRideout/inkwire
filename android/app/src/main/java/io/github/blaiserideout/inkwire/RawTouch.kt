package io.github.blaiserideout.inkwire

import android.content.ComponentName
import android.content.Context
import android.content.ServiceConnection
import android.content.pm.PackageManager
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.util.Log
import rikka.shizuku.Shizuku

/**
 * Optional "raw touch" mode: reads the touchscreen's /dev/input node through a Shizuku user
 * service ([RawTouchService]) instead of Android's touch events, which some tablets drop
 * while the pen hovers. Inkwire then does all palm rejection itself.
 *
 * Contacts arrive on the main thread via [onFrame] with positions in device units; [onDevice]
 * gives each touchscreen's ranges. [onState] reports progress and problems in words.
 */
class RawTouch(
    private val context: Context,
    private val onDevice: (index: Int, axes: EvdevInfo.TouchAxes) -> Unit,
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
            main.post { this@RawTouch.onDevice(index, a) }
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
            if (binder == null || !binder.pingBinder()) {
                Log.w(TAG, "Shizuku service connected with a dead binder")
                report(false, "The Shizuku service didn't start; try turning raw touch off and on")
                return
            }
            val s = IRawTouchService.Stub.asInterface(binder)
            service = s
            if (penWanted) startPenOn(s)
            if (grabWanted) startGrabOn(s)
            if (!wanted) return
            val err = try { s.start(listener) } catch (e: Exception) { e.message ?: "service failed" }
            if (err.isEmpty()) onState(true, "Reading the touchscreen directly") else onState(false, err)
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
        } catch (e: Exception) {
            report(false, "Can't start the Shizuku service: ${e.message}")
        }
    }

    private fun stop() {
        try { service?.stop() } catch (_: Exception) {}
        try { service?.stopPen() } catch (_: Exception) {}
        try { service?.stopGrab() } catch (_: Exception) {}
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
    }
}
