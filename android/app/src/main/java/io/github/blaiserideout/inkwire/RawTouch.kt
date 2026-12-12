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
    private var service: IRawTouchService? = null
    private var bound = false

    private val args by lazy {
        Shizuku.UserServiceArgs(ComponentName(context.packageName, RawTouchService::class.java.name))
            .daemon(false)
            .processNameSuffix("rawtouch")
            .debuggable(false)
            .version(SERVICE_VERSION)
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
    }

    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName?, binder: IBinder?) {
            if (binder == null || !binder.pingBinder()) return
            val s = IRawTouchService.Stub.asInterface(binder)
            service = s
            if (penWanted) startPenOn(s)
            if (!wanted) return
            val err = try { s.start(listener) } catch (e: Exception) { e.message ?: "service failed" }
            if (err.isEmpty()) onState(true, "Reading the touchscreen directly") else onState(false, err)
        }
        override fun onServiceDisconnected(name: ComponentName?) {
            service = null
            if (wanted) onState(false, "Shizuku service stopped")
            if (penWanted) onPenState?.invoke("Shizuku service stopped")
        }
    }

    private val permissionResult = Shizuku.OnRequestPermissionResultListener { code, result ->
        if (code == PERMISSION_REQUEST && (wanted || penWanted)) {
            if (result == PackageManager.PERMISSION_GRANTED) bind()
            else report(false, "Shizuku permission denied")
        }
    }
    private val binderReceived = Shizuku.OnBinderReceivedListener {
        main.post { if ((wanted || penWanted) && !bound) start() }
    }

    private fun report(running: Boolean, message: String) {
        if (wanted) onState(running, message)
        if (penWanted) onPenState?.invoke(message)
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
            if (!wanted) stop()
        }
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
        else if (penWanted) {
            try { service?.stop() } catch (_: Exception) {}
            onState(false, "")
        } else stop()
    }

    val running: Boolean get() = wanted && service != null

    private fun start() {
        if (!Shizuku.pingBinder()) {
            report(false, "Shizuku isn't running: install and start it to read the touchscreen directly")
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
        stop()
        Shizuku.removeRequestPermissionResultListener(permissionResult)
        Shizuku.removeBinderReceivedListener(binderReceived)
    }

    companion object {
        private const val TAG = "inkwire"
        private const val PERMISSION_REQUEST = 4711
        private const val SERVICE_VERSION = 2
    }
}
