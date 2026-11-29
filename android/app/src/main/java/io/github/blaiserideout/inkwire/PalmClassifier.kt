package io.github.blaiserideout.inkwire

/**
 * Per-contact palm rejection. The tablet's own (Wacom/Android) palm rejection comes first:
 * TOOL_TYPE_PALM, FLAG_CANCELED and ACTION_CANCEL always reject a contact. The size and shape
 * check here is a light fallback for palms the system misses, with deliberately loose
 * thresholds so real fingers are not filtered.
 *
 * Each new contact starts PENDING for a short window, because a palm lands edge first and its
 * contact patch grows over the first few tens of milliseconds. A contact becomes PALM if, at
 * any point, it is:
 * - reported as a palm by Android (TOOL_TYPE_PALM, or FLAG_CANCELED from the platform's own
 *   palm detection),
 * - larger than a fingertip (touch major above [palmMajorMm]), or
 * - a long, thin patch (the edge of the hand: major at least [edgeMajorMm] and major/minor of
 *   at least [edgeElongation]).
 * PALM is sticky until the contact lifts, so a palm left on the screen after the pen lifts
 * stays rejected. Otherwise the contact becomes FINGER when the window ends.
 *
 * The pen is only a weak hint: a contact that lands while the pen is touching gets a slightly
 * lower size threshold and a longer window. Fingers are never blocked here (the host ignores
 * touch while the pen is in contact and resumes the moment it lifts).
 *
 * Pure Kotlin (no Android types) so it can be unit tested on the JVM.
 */
class PalmClassifier(
    var enabled: Boolean = true,
    val palmMajorMm: Float = 20f,
    val palmMajorNearPenMm: Float = 17f,
    val edgeMajorMm: Float = 14f,
    val edgeElongation: Float = 2.5f,
    val windowMs: Long = 25,
    val windowNearPenMs: Long = 50,
) {
    enum class Kind { PENDING, FINGER, PALM }

    private class Contact(val startMs: Long, val nearPen: Boolean) {
        var kind = Kind.PENDING
        var maxMajorMm = 0f
    }

    private val contacts = HashMap<Int, Contact>()

    /**
     * Feeds one sample of contact [id] and returns its classification. [majorMm]/[minorMm] are
     * the touch ellipse axes in millimetres (0 when the panel doesn't report them).
     */
    fun update(
        id: Int, tMs: Long, majorMm: Float, minorMm: Float,
        reportedPalm: Boolean, penDown: Boolean,
    ): Kind {
        val c = contacts.getOrPut(id) { Contact(tMs, penDown) }
        if (c.kind == Kind.PALM) return Kind.PALM
        if (reportedPalm) {
            c.kind = Kind.PALM
            return Kind.PALM
        }
        if (!enabled) {
            c.kind = Kind.FINGER
            return Kind.FINGER
        }
        if (majorMm > c.maxMajorMm) c.maxMajorMm = majorMm
        val limit = if (c.nearPen) palmMajorNearPenMm else palmMajorMm
        val tooBig = c.maxMajorMm > limit
        val edge = majorMm >= edgeMajorMm && minorMm > 0f && majorMm / minorMm >= edgeElongation
        if (tooBig || edge) {
            c.kind = Kind.PALM
            return Kind.PALM
        }
        if (c.kind == Kind.PENDING && tMs - c.startMs >= window(c)) c.kind = Kind.FINGER
        return c.kind
    }

    /** Re-evaluates a pending contact without a new sample (the finger may be perfectly still). */
    fun tick(id: Int, tMs: Long): Kind {
        val c = contacts[id] ?: return Kind.FINGER
        if (c.kind == Kind.PENDING && tMs - c.startMs >= window(c)) c.kind = Kind.FINGER
        return c.kind
    }

    fun kind(id: Int): Kind? = contacts[id]?.kind

    /** The contact lifted (or was cancelled); forget it. */
    fun remove(id: Int) { contacts.remove(id) }

    fun clear() = contacts.clear()

    fun windowFor(penDown: Boolean): Long = if (penDown) windowNearPenMs else windowMs

    private fun window(c: Contact) = windowFor(c.nearPen)
}
