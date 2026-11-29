package io.github.blaiserideout.inkwire

import android.content.Context
import android.hardware.usb.UsbAccessory
import android.hardware.usb.UsbManager
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.ParcelFileDescriptor
import android.util.Log
import java.io.IOException
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket

/**
 * Accepts host connections over the three bindings in PROTOCOL.md §1 and runs one
 * session at a time:
 *  - aoa: the host switches the tablet into Android Open Accessory mode; Android
 *    launches us with the accessory and we read/write its bulk endpoints as an fd.
 *  - adb: we listen on 127.0.0.1:47820; the host runs `adb forward`.
 *  - tcp: with Wi-Fi enabled we listen on all interfaces and advertise _inkwire._tcp.
 * A new connection replaces the current one (AOA plugged in while on Wi-Fi wins).
 */
class Connections(
    private val context: Context,
    private val bridge: NativeBridge,
    private val onStatus: (String) -> Unit,
) {
    private var server: ServerSocket? = null
    private var acceptThread: Thread? = null
    private var sessionThread: Thread? = null
    private val sessionLock = Object()
    private var nsdListener: NsdManager.RegistrationListener? = null
    @Volatile private var running = false

    fun start(allowWifi: Boolean, deviceName: String) {
        stop()
        running = true
        val bindAddr = if (allowWifi) InetAddress.getByName("0.0.0.0") else InetAddress.getLoopbackAddress()
        val ss = try {
            ServerSocket().apply {
                reuseAddress = true
                bind(InetSocketAddress(bindAddr, Proto.DEFAULT_PORT))
            }
        } catch (e: IOException) {
            Log.e(TAG, "listen failed", e)
            onStatus("Can't listen on port ${Proto.DEFAULT_PORT}: ${e.message}")
            null
        }
        server = ss
        if (ss != null) {
            acceptThread = Thread({ acceptLoop(ss) }, "inkwire-accept").apply { start() }
            onStatus(if (allowWifi) "Waiting for host (USB or Wi-Fi)" else "Waiting for host (USB)")
        }
        if (allowWifi) advertise(deviceName)
        checkAccessories()
    }

    fun stop() {
        running = false
        nsdListener?.let {
            try { (context.getSystemService(Context.NSD_SERVICE) as NsdManager).unregisterService(it) } catch (_: Exception) {}
        }
        nsdListener = null
        try { server?.close() } catch (_: IOException) {}
        server = null
        acceptThread?.join(500)
        acceptThread = null
        bridge.stopSession()
        sessionThread?.join(2000)
        sessionThread = null
    }

    private fun acceptLoop(ss: ServerSocket) {
        while (running) {
            val sock: Socket = try { ss.accept() } catch (_: IOException) { break }
            try {
                sock.tcpNoDelay = true
                sock.receiveBufferSize = 4 shl 20
                val pfd = ParcelFileDescriptor.fromSocket(sock)
                val kind = if (sock.inetAddress.isLoopbackAddress) "USB (adb)" else "Wi-Fi ${sock.inetAddress.hostAddress}"
                runSession(pfd, kind) { try { sock.close() } catch (_: IOException) {} }
            } catch (e: IOException) {
                Log.w(TAG, "accept handling failed", e)
                try { sock.close() } catch (_: IOException) {}
            }
        }
    }

    /** Called on start and when Android delivers USB_ACCESSORY_ATTACHED. */
    fun checkAccessories(fromIntent: UsbAccessory? = null) {
        val usb = context.getSystemService(Context.USB_SERVICE) as UsbManager
        val acc = fromIntent ?: usb.accessoryList?.firstOrNull {
            it.manufacturer == Proto.AOA_MANUFACTURER && it.model == Proto.AOA_MODEL
        } ?: return
        if (!usb.hasPermission(acc)) {
            // Permission is granted automatically when we were launched by the accessory
            // intent filter; otherwise the user re-plugs and accepts the dialog.
            onStatus("USB accessory found; reconnect the cable and allow Inkwire")
            return
        }
        val pfd = usb.openAccessory(acc) ?: run {
            onStatus("Couldn't open USB accessory")
            return
        }
        runSession(pfd, "USB (accessory)") {}
    }

    private fun runSession(pfd: ParcelFileDescriptor, kind: String, cleanup: () -> Unit) {
        synchronized(sessionLock) {
            // Newest connection wins: stop the current one first.
            sessionThread?.let {
                bridge.stopSession()
                it.join(2000)
            }
            sessionThread = Thread({
                Log.i(TAG, "session start: $kind")
                onStatus("Connected via $kind")
                try {
                    bridge.runSession(pfd.fd)
                } finally {
                    try { pfd.close() } catch (_: IOException) {}
                    cleanup()
                    Log.i(TAG, "session end: $kind")
                }
            }, "inkwire-session").apply {
                priority = Thread.MAX_PRIORITY
                start()
            }
        }
    }

    private fun advertise(deviceName: String) {
        val nsd = context.getSystemService(Context.NSD_SERVICE) as NsdManager
        val info = NsdServiceInfo().apply {
            serviceName = deviceName
            serviceType = Proto.MDNS_SERVICE
            port = Proto.DEFAULT_PORT
            setAttribute("v", Proto.VERSION)
            setAttribute("name", deviceName)
        }
        val l = object : NsdManager.RegistrationListener {
            override fun onServiceRegistered(i: NsdServiceInfo) { Log.i(TAG, "mDNS registered ${i.serviceName}") }
            override fun onRegistrationFailed(i: NsdServiceInfo, code: Int) { Log.w(TAG, "mDNS failed $code") }
            override fun onServiceUnregistered(i: NsdServiceInfo) {}
            override fun onUnregistrationFailed(i: NsdServiceInfo, code: Int) {}
        }
        nsd.registerService(info, NsdManager.PROTOCOL_DNS_SD, l)
        nsdListener = l
    }

    companion object { private const val TAG = "inkwire" }
}
