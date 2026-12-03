package io.github.blaiserideout.inkwire

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Handler
import android.os.Looper
import android.util.Log

/**
 * Finds computers running the Inkwire host on the local network (PROTOCOL.md §1.2): they
 * advertise `_inkwire-host._tcp` with TXT `id` and `name`. The app then names the one it
 * picked in its own `_inkwire._tcp` advertisement, and that host connects to us.
 *
 * Callbacks arrive on the main thread.
 */
class HostDiscovery(context: Context, private val onChange: (List<Host>) -> Unit) {
    data class Host(val id: String, val name: String, val address: String)

    private val nsd = context.getSystemService(Context.NSD_SERVICE) as NsdManager
    private val main = Handler(Looper.getMainLooper())
    private var listener: NsdManager.DiscoveryListener? = null
    /** Keyed by service name; only touched on the main thread. */
    private val hosts = linkedMapOf<String, Host>()
    // Before Android 14 NsdManager resolves one service at a time.
    private val resolveQueue = ArrayDeque<NsdServiceInfo>()
    private var resolving = false
    private var generation = 0

    val current: List<Host> get() = hosts.values.toList()

    fun start() {
        if (listener != null) return
        val gen = ++generation
        val l = object : NsdManager.DiscoveryListener {
            override fun onDiscoveryStarted(type: String) { Log.i(TAG, "looking for hosts") }
            override fun onDiscoveryStopped(type: String) {}
            override fun onStartDiscoveryFailed(type: String, code: Int) {
                Log.w(TAG, "host discovery failed: $code")
                main.post { if (gen == generation) listener = null }
            }
            override fun onStopDiscoveryFailed(type: String, code: Int) {}
            override fun onServiceFound(info: NsdServiceInfo) = main.post {
                if (gen != generation) return@post
                resolveQueue.addLast(info)
                resolveNext()
            }.let {}
            override fun onServiceLost(info: NsdServiceInfo) = main.post {
                if (gen != generation) return@post
                if (hosts.remove(info.serviceName) != null) onChange(current)
            }.let {}
        }
        listener = l
        try {
            nsd.discoverServices(Proto.MDNS_HOST_SERVICE, NsdManager.PROTOCOL_DNS_SD, l)
        } catch (e: Exception) {
            Log.w(TAG, "host discovery failed", e)
            listener = null
        }
    }

    fun stop() {
        generation++
        listener?.let { try { nsd.stopServiceDiscovery(it) } catch (_: Exception) {} }
        listener = null
        resolveQueue.clear()
        resolving = false
        if (hosts.isNotEmpty()) {
            hosts.clear()
            onChange(current)
        }
    }

    private fun resolveNext() {
        if (resolving) return
        val info = resolveQueue.removeFirstOrNull() ?: return
        resolving = true
        val gen = generation
        @Suppress("DEPRECATION")
        nsd.resolveService(info, object : NsdManager.ResolveListener {
            override fun onResolveFailed(i: NsdServiceInfo, code: Int) = main.post {
                if (gen != generation) return@post
                Log.w(TAG, "couldn't resolve ${i.serviceName}: $code")
                resolving = false
                resolveNext()
            }.let {}

            override fun onServiceResolved(i: NsdServiceInfo) = main.post {
                if (gen != generation) return@post
                resolving = false
                val attrs = i.attributes
                val id = attrs["id"]?.toString(Charsets.UTF_8).orEmpty()
                @Suppress("DEPRECATION")
                val addr = i.host?.hostAddress.orEmpty()
                if (id.isNotEmpty()) {
                    val name = attrs["name"]?.toString(Charsets.UTF_8)?.takeIf { it.isNotEmpty() } ?: i.serviceName
                    val h = Host(id, name, addr)
                    if (hosts[i.serviceName] != h) {
                        hosts[i.serviceName] = h
                        Log.i(TAG, "host \"$name\" at $addr")
                        onChange(current)
                    }
                }
                resolveNext()
            }.let {}
        })
    }

    companion object { private const val TAG = "inkwire" }
}

/**
 * Which host the tablet asks to connect: the one the user tapped or last used, or else the
 * only one on the network. Never switches away from a chosen host on its own, so a second
 * computer appearing doesn't take the tablet over. Returns the id to advertise ("" for none).
 */
fun pickHost(chosen: String, hosts: List<HostDiscovery.Host>): String = when {
    chosen.isNotEmpty() -> chosen
    hosts.map { it.id }.distinct().size == 1 -> hosts.first().id
    else -> ""
}
