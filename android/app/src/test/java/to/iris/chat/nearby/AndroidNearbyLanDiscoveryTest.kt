package to.iris.chat.nearby

import java.util.concurrent.Executors
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class AndroidNearbyLanDiscoveryTest {
    @Test
    fun postToExecutorIfOpenSilentlyDropsLateCallbacksAfterClose() {
        val executor = Executors.newSingleThreadExecutor()
        var closed = false
        var ran = 0
        try {
            closed = true
            assertFalse(postToExecutorIfOpen(executor, { closed }) { ran++ })
            executor.shutdownNow()
            assertFalse(postToExecutorIfOpen(executor, { false }) { ran++ })
            assertEquals(0, ran)
        } finally {
            executor.shutdownNow()
        }
    }

    @Test
    fun legacyNsdResolveQueueSerializesPeersAdvancesOnFailureAndIgnoresStaleCallbacks() {
        val started = mutableListOf<Pair<Int, String>>()
        lateinit var queue: LegacyNsdResolveQueue<String>
        queue =
            LegacyNsdResolveQueue(maxPending = 8) { generation, instanceName, _ ->
                started += generation to instanceName
                instanceName != "sync-throw"
            }

        queue.enqueue("peer-a", "svc-a")
        queue.enqueue("peer-b", "svc-b")
        queue.enqueue("sync-throw", "svc-bad")
        queue.enqueue("peer-c", "svc-c")
        queue.enqueue("peer-lost", "svc-lost")
        // Removing a pending peer skips it before it ever starts resolving.
        queue.remove("peer-lost")

        assertEquals(listOf(0 to "peer-a"), started)
        assertTrue(queue.isCurrent(0, "peer-a"))

        // Resolution failure on peer-a advances to peer-b.
        queue.finish(0, "peer-a")
        assertEquals(listOf(0 to "peer-a", 0 to "peer-b"), started)

        // Finishing peer-b skips sync-throw (which returned false) and starts peer-c.
        queue.finish(0, "peer-b")
        assertEquals(listOf(0 to "peer-a", 0 to "peer-b", 0 to "sync-throw", 0 to "peer-c"), started)

        // Clearing invalidates in-flight peer-c so late callbacks are ignored.
        queue.clear()
        assertFalse(queue.isCurrent(0, "peer-c"))
        queue.enqueue("peer-d", "svc-d")
        assertEquals(1 to "peer-d", started.last())
        queue.finish(0, "peer-c")
        assertTrue(queue.isCurrent(1, "peer-d"))
    }
}
