package dev.clipsync.app

import org.json.JSONException
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test

class ReleaseTest {
    private fun manifest(version: String, file: String = Updater.APK, tag: String = "v$version") =
        """{"version":"$version","tag":"$tag","files":{"$file":"abc"}}"""

    @Test
    fun comparesVersionsAsNumbers() {
        val versions = mapOf(
            "1.10.0" to true, "2.0.0" to true, "1.9.4" to true,
            "1.9.3" to false, "1.9.2" to false, "0.99.99" to false,
        )
        for ((version, newer) in versions) {
            assertEquals(version, newer, Release.parse(manifest(version)).isNewerThan("1.9.3"))
        }
    }

    @Test
    fun rejectsWhatItCannotInstall() {
        for (version in listOf("1.10", "1.10.0.1", "v1.10.0", "1..0", "1.10.0/../x", "")) {
            assertThrows(version, JSONException::class.java) { Release.parse(manifest(version)) }
        }
        assertThrows(JSONException::class.java) { Release.parse(manifest("2.0.0", "other.apk")) }
        for (tag in listOf("windows-v2.0.0", "v2.0.1", "../v2.0.0", "")) {
            assertThrows(tag, JSONException::class.java) { Release.parse(manifest("2.0.0", tag = tag)) }
        }
    }

    @Test
    fun survivesBeingStored() {
        val release = Release("1.2.3", "android-v1.2.3", "abc")
        assertEquals(release, Release.parse(release.toJson()))
    }
}
