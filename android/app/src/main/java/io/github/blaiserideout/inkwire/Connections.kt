package io.github.blaiserideout.inkwire

import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.hardware.usb.UsbAccessory
import android.hardware.usb.UsbManager
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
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
 *  - tcp: with Wi-Fi enabled we listen on all interfaces and advertise _inkwire._tcp, with
 *    TXT host=<id> naming the computer we picked (HostDiscovery); that host connects to us.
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
    private var deviceName = ""
    /** Host id advertised in TXT `host` ("" until one is picked). */
    private var hostId = ""
    // An advertisement is being withdrawn; register again once that is done.
    private var unregistering = false
    private var readvertise = false
    // Keeps the Wi-Fi radio out of power save while a session runs, which
    // otherwise adds tens of milliseconds of jitter to the Wi-Fi link.
    private val wifiLock: WifiManager.WifiLock? = try {
        (context.applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager)
            .createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "inkwire:stream")
            .apply { setReferenceCounted(false) }
    } catch (e: Exception) {
        Log.w(TAG, "no low-latency Wi-Fi lock", e)
        null
    }

    /** (Re)starts the listener. Running sessions are not affected. */
    fun listen(allowWifi: Boolean, deviceName: String, hostId: String) {
        stopListener()
        this.allowWifi = allowWifi
        this.deviceName = deviceName
        this.hostId = hostId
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
        if (allowWifi) advertise()
        checkAccessories()
        updateWifiLock()
    }

    /** Names the host we want to connect us (re-advertises if it changed). Main thread. */
    fun setHost(id: String) {
        if (id == hostId) return
        hostId = id
        if (!listening || !allowWifi) return
        readvertise = true
        if (!unregistering) readvertiseStep()
    }

    /** Withdraws the current advertisement, or once none is up, advertises again. */
    private fun readvertiseStep() {
        if (!readvertise || !listening || !allowWifi) return
        if (withdraw()) return  // continues from onServiceUnregistered
        readvertise = false
        advertise()
    }

    /** Starts withdrawing the advertisement; true if one was up. */
    private fun withdraw(): Boolean {
        val l = nsdListener ?: return false
        nsdListener = null
        return try {
            (context.getSystemService(Context.NSD_SERVICE) as NsdManager).unregisterService(l)
            unregistering = true
            true
        } catch (_: Exception) { false }
    }

    private fun stopListener() {
        listening = false
        main.removeCallbacks(reopenAccessory)
        readvertise = false
        withdraw()
        try { server?.close() } catch (_: IOException) {}
        server = null
        acceptThread?.join(500)
        acceptThread = null
    }

    /** Shuts everything down (app exiting). */
    fun shutdown() {
        stopListener()
        permissionReceiver?.let { try { context.unregisterReceiver(it) } catch (_: Exception) {} }
        permissionReceiver = null
        bridge.stopSessions()
        val threads = synchronized(sessionThreads) { sessionThreads.toList() }
        threads.forEach { it.join(2000) }
        updateWifiLock()
    }

    /** Holds the low-latency Wi-Fi lock while any session runs and Wi-Fi is allowed. */
    @Synchronized
    private fun updateWifiLock() {
        val l = wifiLock ?: return
        val want = allowWifi && hasSession
        try {
            if (want && !l.isHeld) l.acquire() else if (!want && l.isHeld) l.release()
        } catch (e: Exception) {
            Log.w(TAG, "Wi-Fi lock", e)
        }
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

    /** A session runs on the USB accessory (only one can: it's one stream). */
    private val accessoryOpen = java.util.concurrent.atomic.AtomicBoolean(false)
    private val main = android.os.Handler(android.os.Looper.getMainLooper())
    private var reopenDelayMs = ACCESSORY_REOPEN_MIN_MS
    private val reopenAccessory = Runnable { if (listening) checkAccessories() }
    /** The next accessory stream says the user just opened the app (HELLO_DEVICE flag). */
    @Volatile private var userOpened = false
    @Volatile private var restartAccessory = false

    /** The app is starting: its first accessory stream tells the host the user opened it. */
    fun markUserOpened() { userOpened = true }

    /**
     * The user brought the app to the front while no session runs. The computer may be idle
     * (session ended on purpose); a new HELLO_DEVICE flagged "user opened" lets it ask
     * whether to start one. The waiting accessory stream already sent its HELLO_DEVICE, so
     * it is restarted. Main thread; only while no session is running.
     */
    fun userOpenedApp() {
        userOpened = true
        if (accessoryOpen.get()) {
            restartAccessory = true
            bridge.stopSessions()
        } else {
            checkAccessories()
        }
    }

    /**
     * Called on start, when Android delivers USB_ACCESSORY_ATTACHED (replug), and after an
     * accessory session ends. The tablet stays in accessory mode after a session (USB has no
     * hang-up), so we open the accessory again at once and wait there, with HELLO_DEVICE
     * queued, for the computer's next session (e.g. "Start session" in its tray).
     */
    fun checkAccessories(fromIntent: UsbAccessory? = null) {
        if (accessoryOpen.get()) return
        val usb = context.getSystemService(Context.USB_SERVICE) as UsbManager
        val acc = fromIntent ?: usb.accessoryList?.firstOrNull {
            it.manufacturer == Proto.AOA_MANUFACTURER && it.model == Proto.AOA_MODEL
        } ?: return
        if (!usb.hasPermission(acc)) {
            // Granted automatically when Android launched us for the accessory. Not when
            // the tablet was already in accessory mode as we started (e.g. the app was
            // reinstalled mid-session): ask, instead of making the user replug.
            requestPermission(usb, acc)
            return
        }
        if (!accessoryOpen.compareAndSet(false, true)) return
        val pfd = try { usb.openAccessory(acc) } catch (e: Exception) { null } ?: run {
            accessoryOpen.set(false)
            onStatus("Couldn't open USB accessory")
            return
        }
        val started = android.os.SystemClock.uptimeMillis()
        val opened = userOpened
        userOpened = false
        runSession(pfd, "USB (accessory)", opened) {
            accessoryOpen.set(false)
            // A session that ended at once (error) backs off; a real one reopens right away.
            val quick = android.os.SystemClock.uptimeMillis() - started < 2000
            val restart = restartAccessory
            restartAccessory = false
            main.post {
                reopenDelayMs = if (quick && !restart) (reopenDelayMs * 2).coerceAtMost(ACCESSORY_REOPEN_MAX_MS) else ACCESSORY_REOPEN_MIN_MS
                main.removeCallbacks(reopenAccessory)
                main.postDelayed(reopenAccessory, reopenDelayMs)
            }
        }
    }

    private var permissionReceiver: BroadcastReceiver? = null

    /** Shows Android's "allow Inkwire to access this USB accessory" dialog, once at a time. */
    private fun requestPermission(usb: UsbManager, acc: UsbAccessory) {
        if (permissionReceiver != null) return
        onStatus("USB accessory found; allow Inkwire to use it")
        val r = object : BroadcastReceiver() {
            override fun onReceive(c: Context, i: Intent) {
                try { context.unregisterReceiver(this) } catch (_: Exception) {}
                permissionReceiver = null
                if (i.getBooleanExtra(UsbManager.EXTRA_PERMISSION_GRANTED, false)) {
                    if (listening) checkAccessories()
                } else {
                    onStatus("USB access not allowed; reconnect the cable to ask again")
                }
            }
        }
        val filter = IntentFilter(ACTION_USB_PERMISSION)
        if (Build.VERSION.SDK_INT >= 33) {
            context.registerReceiver(r, filter, Context.RECEIVER_NOT_EXPORTED)
        } else {
            @Suppress("UnspecifiedRegisterReceiverFlag")
            context.registerReceiver(r, filter)
        }
        permissionReceiver = r
        // Mutable: UsbManager adds EXTRA_PERMISSION_GRANTED. Explicit (package set), as
        // Android 14 requires for a mutable PendingIntent.
        val pi = PendingIntent.getBroadcast(
            context, 0, Intent(ACTION_USB_PERMISSION).setPackage(context.packageName),
            PendingIntent.FLAG_MUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        try {
            usb.requestPermission(acc, pi)
        } catch (e: Exception) {
            Log.w(TAG, "USB permission request", e)
            try { context.unregisterReceiver(r) } catch (_: Exception) {}
            permissionReceiver = null
            onStatus("USB accessory found; reconnect the cable and allow Inkwire")
        }
    }

    private fun runSession(pfd: ParcelFileDescriptor, kind: String, userOpened: Boolean = false, cleanup: () -> Unit) {
        val t = Thread({
            Log.i(TAG, "session start: $kind")
            try {
                bridge.runSession(pfd.fd, wifiAddresses(), kind, userOpened)
            } finally {
                try { pfd.close() } catch (_: IOException) {}
                cleanup()
                synchronized(sessionThreads) { sessionThreads.remove(Thread.currentThread()) }
                updateWifiLock()
                Log.i(TAG, "session end: $kind")
            }
        }, "inkwire-session")
        t.priority = Thread.MAX_PRIORITY
        synchronized(sessionThreads) { sessionThreads.add(t) }
        updateWifiLock()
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

    private fun advertise() {
        val nsd = context.getSystemService(Context.NSD_SERVICE) as NsdManager
        val info = NsdServiceInfo().apply {
            serviceName = deviceName
            serviceType = Proto.MDNS_SERVICE
            port = Proto.DEFAULT_PORT
            setAttribute("v", Proto.VERSION)
            setAttribute("name", deviceName)
            setAttribute("host", hostId)
        }
        val unregistered = Runnable {
            unregistering = false
            readvertiseStep()
        }
        val l = object : NsdManager.RegistrationListener {
            override fun onServiceRegistered(i: NsdServiceInfo) { Log.i(TAG, "mDNS registered ${i.serviceName} (host ${hostId.ifEmpty { "none" }})") }
            override fun onRegistrationFailed(i: NsdServiceInfo, code: Int) { Log.w(TAG, "mDNS failed $code") }
            override fun onServiceUnregistered(i: NsdServiceInfo) { main.post(unregistered) }
            override fun onUnregistrationFailed(i: NsdServiceInfo, code: Int) { main.post(unregistered) }
        }
        nsd.registerService(info, NsdManager.PROTOCOL_DNS_SD, l)
        nsdListener = l
    }

    companion object {
        private const val TAG = "inkwire"
        private const val ACCESSORY_REOPEN_MIN_MS = 300L
        private const val ACCESSORY_REOPEN_MAX_MS = 10_000L
        private const val ACTION_USB_PERMISSION = "io.github.blaiserideout.inkwire.USB_PERMISSION"
    }
}
