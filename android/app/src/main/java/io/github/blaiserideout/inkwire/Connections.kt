package io.github.blaiserideout.inkwire

import android.content.Context
import android.hardware.usb.UsbAccessory
import android.hardware.usb.UsbManager
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.ParcelFileDescriptor
import android.util.Log
import java.io.IOException
import java.net.Inet4Address
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.NetworkInterface
import java.net.ServerSocket
import java.net.Socket

/**
 * Accepts host connections over the three bindings in PROTOCOL.md §1:
 *  - aoa: the host switches the tablet into Android Open Accessory mode; Android
 *    launches us with the accessory and we read/write its bulk endpoints as an fd.
 *  - adb: we listen on 127.0.0.1:47820; the host runs `adb forward`.
 *  - tcp: with Wi-Fi enabled we listen on all interfaces and advertise _inkwire._tcp.
 *
 * Connections are never refused while one is active: when a link comes back (USB
 * replugged while running over Wi-Fi), the host opens a second stream and the native
 * side switches to it once its handshake completes, then drops the old one (§1.1).
 * The listener keeps running while the app is in the background, so the host can
 * reconnect after the tablet wakes.
 */
class Connections(
    private val context: Context,
    private val bridge: NativeBridge,
    private val onStatus: (String) -> Unit,
) {
    private var server: ServerSocket? = null
    private var acceptThread: Thread? = null
    private val sessionThreads = mutableSetOf<Thread>()
    private var nsdListener: NsdManager.RegistrationListener? = null
    @Volatile private var allowWifi = false
    @Volatile private var listening = false

    /** (Re)starts the listener. Running sessions are not affected. */
    fun listen(allowWifi: Boolean, deviceName: String) {
        stopListener()
        this.allowWifi = allowWifi
        listening = true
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
        if (ss != null) acceptThread = Thread({ acceptLoop(ss) }, "inkwire-accept").apply { start() }
        if (allowWifi) advertise(deviceName)
        checkAccessories()
    }

    private fun stopListener() {
        listening = false
        nsdListener?.let {
            try { (context.getSystemService(Context.NSD_SERVICE) as NsdManager).unregisterService(it) } catch (_: Exception) {}
        }
        nsdListener = null
        try { server?.close() } catch (_: IOException) {}
        server = null
        acceptThread?.join(500)
        acceptThread = null
    }

    /** Shuts everything down (app exiting). */
    fun shutdown() {
        stopListener()
        bridge.stopSessions()
        val threads = synchronized(sessionThreads) { sessionThreads.toList() }
        threads.forEach { it.join(2000) }
    }

    val hasSession: Boolean get() = synchronized(sessionThreads) { sessionThreads.isNotEmpty() }

    private fun acceptLoop(ss: ServerSocket) {
        while (listening) {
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

    /** Called on start and when Android delivers USB_ACCESSORY_ATTACHED (replug). */
    fun checkAccessories(fromIntent: UsbAccessory? = null) {
        val usb = context.getSystemService(Context.USB_SERVICE) as UsbManager
        val acc = fromIntent ?: usb.accessoryList?.firstOrNull {
            it.manufacturer == Proto.AOA_MANUFACTURER && it.model == Proto.AOA_MODEL
        } ?: return
        if (!usb.hasPermission(acc)) {
            // Granted automatically when we were launched by the accessory intent filter;
            // otherwise the user re-plugs and accepts the dialog.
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
        val t = Thread({
            Log.i(TAG, "session start: $kind")
            try {
                bridge.runSession(pfd.fd, wifiAddresses(), kind)
            } finally {
                try { pfd.close() } catch (_: IOException) {}
                cleanup()
                synchronized(sessionThreads) { sessionThreads.remove(Thread.currentThread()) }
                Log.i(TAG, "session end: $kind")
            }
        }, "inkwire-session")
        t.priority = Thread.MAX_PRIORITY
        synchronized(sessionThreads) { sessionThreads.add(t) }
        t.start()
    }

    /** "ip:port,..." for HELLO_DEVICE, so the host can fall back to Wi-Fi without mDNS. */
    private fun wifiAddresses(): String {
        if (!allowWifi) return ""
        return try {
            NetworkInterface.getNetworkInterfaces().toList()
                .filter { it.isUp && !it.isLoopback && !it.isVirtual }
                .flatMap { it.inetAddresses.toList() }
                .filterIsInstance<Inet4Address>()
                .filter { !it.isLoopbackAddress && !it.isLinkLocalAddress }
                .joinToString(",") { "${it.hostAddress}:${Proto.DEFAULT_PORT}" }
        } catch (_: Exception) { "" }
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
