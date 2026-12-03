package io.github.blaiserideout.inkwire

import org.junit.Assert.assertEquals
import org.junit.Test

class PickHostTest {
    private val a = HostDiscovery.Host("aaa", "desk", "192.168.1.2")
    private val b = HostDiscovery.Host("bbb", "laptop", "192.168.1.3")

    @Test fun nothingFound() = assertEquals("", pickHost("", emptyList()))

    @Test fun onlyHostIsPicked() = assertEquals("aaa", pickHost("", listOf(a)))

    @Test fun sameHostOnTwoInterfaces() = assertEquals("aaa", pickHost("", listOf(a, a.copy(address = "10.0.0.2"))))

    @Test fun severalHostsWaitForATap() = assertEquals("", pickHost("", listOf(a, b)))

    @Test fun lastUsedWins() = assertEquals("bbb", pickHost("bbb", listOf(a, b)))

    @Test fun lastUsedKeptWhileAway() = assertEquals("bbb", pickHost("bbb", listOf(a)))
}
