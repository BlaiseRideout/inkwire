package io.github.blaiserideout.inkwire

import java.nio.ByteBuffer

/** Thin wrapper over the native client (libinkwire.so). One instance per Activity. */
class NativeBridge(
    info: DeviceProbe.Info,
    wifiAssist: Boolean,
    preset: Int,
    private val onConfigureCb: (width: Int, height: Int, refreshMhz: Int) -> Unit,
    private val onStatusCb: (String) -> Unit,
    private val onEndedCb: (kind: Int, message: String) -> Unit,
    private val onRefreshCb: (refreshMhz: Int) -> Unit,
    private val onPresetCb: (preset: Int, flags: Int) -> Unit,
) {
    private var handle: Long = nativeCreate(
        info.panelWidth, info.panelHeight, info.physicalWidthUm, info.physicalHeightUm,
        info.refreshMhz, info.inputCaps, info.maxTouchPoints, info.penMaxTiltDeg,
        info.name, info.appVersion, wifiAssist, preset,
    )

    val ok: Boolean get() = handle != 0L
    val hasPyroWave: Boolean get() = handle != 0L && nativeHasPyroWave(handle)

    fun setSurface(surface: android.view.Surface?) { if (ok) nativeSetSurface(handle, surface) }
    /**
     * Blocks until the session on [fd] ends. Call from a background thread. Several may run at
     * once: a newer connection takes over the screen when its handshake completes.
     */
    fun runSession(fd: Int, wifiAddrs: String, linkName: String) {
        if (ok) nativeRunSession(handle, fd, wifiAddrs, linkName)
    }

    /** Multi-line debug stats for the current session (last one-second window). */
    fun debugStats(): String = if (ok) nativeDebugStats(handle) else "Vulkan is not available"
    /** Stops every running session without BYE (app shutting down). */
    fun stopSessions() { if (ok) nativeStopSession(handle) }
    /** Intentional end from the tablet: BYE reason 1. */
    fun endSession() { if (ok) nativeEndSession(handle) }
    /** The tablet's refresh setting changed; [0] is the new native target. */
    fun setDisplayModes(refreshMhz: IntArray) { if (ok) nativeSetDisplayModes(handle, refreshMhz) }
    fun send(type: Int, buf: ByteBuffer, len: Int): Boolean = ok && nativeSend(handle, type, buf, len)
    /** The panel is now at [mhz]; confirms SET_REFRESH to the host. */
    fun reportRefresh(mhz: Int) { if (ok) nativeReportRefresh(handle, mhz) }
    /** 0 = prefer responsiveness, 1 = prefer quality. Sent to the host (PREFERENCES). */
    fun setPreset(preset: Int) { if (ok) nativeSetPreset(handle, preset) }
    fun setLowLatency(on: Boolean) { if (ok) nativeSetLowLatency(handle, on) }

    fun destroy() {
        if (ok) nativeDestroy(handle)
        handle = 0
    }

    // Called from native threads.
    @Suppress("unused")
    private fun onConfigure(width: Int, height: Int, refreshMhz: Int) = onConfigureCb(width, height, refreshMhz)
    @Suppress("unused")
    private fun onStatus(status: String) = onStatusCb(status)
    @Suppress("unused")
    private fun onRefresh(mhz: Int) = onRefreshCb(mhz)
    @Suppress("unused")
    /** [packed]: preset in the low byte, PREFERENCES flags above it. */
    private fun onPreset(packed: Int) = onPresetCb(packed and 0xff, (packed shr 8) and 0xff)
    @Suppress("unused")
    private fun onEnded(kind: Int, message: String) = onEndedCb(kind, message)

    private external fun nativeCreate(
        panelW: Int, panelH: Int, physWUm: Int, physHUm: Int, refreshMhz: IntArray, inputCaps: Int,
        maxTouch: Int, penTiltDeg: Int, name: String, version: String, wifiAssist: Boolean, preset: Int,
    ): Long
    private external fun nativeDestroy(handle: Long)
    private external fun nativeHasPyroWave(handle: Long): Boolean
    private external fun nativeSetSurface(handle: Long, surface: android.view.Surface?)
    private external fun nativeRunSession(handle: Long, fd: Int, wifiAddrs: String, linkName: String)
    private external fun nativeDebugStats(handle: Long): String
    private external fun nativeStopSession(handle: Long)
    private external fun nativeEndSession(handle: Long)
    private external fun nativeSend(handle: Long, type: Int, buf: ByteBuffer, len: Int): Boolean
    private external fun nativeReportRefresh(handle: Long, mhz: Int)
    private external fun nativeSetPreset(handle: Long, preset: Int)
    private external fun nativeSetDisplayModes(handle: Long, refreshMhz: IntArray)
    private external fun nativeSetLowLatency(handle: Long, on: Boolean)

    companion object {
        init { System.loadLibrary("inkwire") }
    }
}
