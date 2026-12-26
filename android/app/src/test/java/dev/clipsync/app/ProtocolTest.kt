package dev.clipsync.app

import java.security.GeneralSecurityException
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import org.json.JSONObject

/** 向量与 client/src/protocol.rs 中的测试完全相同。 */
class ProtocolTest {
    private companion object {
        const val DEVICE_SEALED = "-QL0gkNMBx-y5z_tOey3CNPaP-nioNs0Muk-npJIIVYXrt5n8uiiqtD7zqlB-7Po"
    }

    private val key = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"
    private val id = "00112233445566778899aabbccddeeff"
    private val nonce = Keys.decode("ZGVmZ2hpamtsbW5v")
    private val plain = """{"ts":1700000000000,"dev":"测试","text":"hello 剪贴板"}"""
    private val sealed =
        "-QLukAwTFBKgMbpW4XMSGs_IYLbi_pwjfrduF06n64SSGElAw9pdxHGk4HcX_W5x2RD9iaoQnWJ_Ou60U0Zww3jww3jsnl0Z8nrKIg"
    private val keys = Keys(Keys.decode(key))

    @Test
    fun matchesSharedVector() {
        assertEquals("gLFSXeenbNQeyJts9Xu6f-iixaD_QdQxa3XZCLmUPU8", keys.auth)
        assertEquals(sealed, Keys.encode(keys.encrypt(id, nonce, plain.toByteArray())))
        assertEquals(plain, String(keys.decrypt(id, nonce, Keys.decode(sealed))))
    }

    @Test
    fun rejectsTampering() {
        assertThrows(GeneralSecurityException::class.java) {
            keys.decrypt("f".repeat(32), nonce, Keys.decode(sealed))
        }
    }

    @Test
    fun opensFileVectors() {
        val sealedMeta =
            "-QLukAwTFBKgMbpW4XMSGs_IYLbi_pwjfrduF06n64SSGElA0c1K3XGk4H4QoDA81dcaQi_BC77AY0ZsZijgQBSiyuRraeiH6YWxCMX1uARbtDRvTKmnE5ZnEeX6iQ"
        val meta = keys.decrypt(FileTransfer.metaLabel(id), nonce, Keys.decode(sealedMeta))
        assertEquals(FileMeta(1_700_000_000_000, "测试", "ab12", "报告.pdf", 5), FileMeta.parse(String(meta)))
        val chunk = Keys.decode("ZGVmZ2hpamtsbW5v6kX2j0H1Jldns93UNHx3sJmsHCfV")
        assertEquals("hello", String(keys.openBytes(FileTransfer.chunkLabel(id, 0, 1), chunk)))
        assertThrows(GeneralSecurityException::class.java) {
            keys.openBytes(FileTransfer.chunkLabel(id, 1, 2), chunk)
        }
        assertThrows(GeneralSecurityException::class.java) { keys.openBytes(id, chunk.copyOf(5)) }
        assertEquals("往返", String(keys.openBytes("a", keys.sealBytes("a", "往返".toByteArray()))))
    }

    /** 与 protocol.rs 中的 opens_device_vector 相同。 */
    @Test
    fun opensDeviceVector() {
        val plainInfo = """{"name":"测试","os":"android"}"""
        assertEquals(DEVICE_SEALED, Keys.encode(keys.encrypt(Devices.label(id), nonce, plainInfo.toByteArray())))
        val frame = JSONObject().put("dev", id).put("n", Keys.encode(nonce)).put("c", DEVICE_SEALED)
            .put("online", true).put("seen", 7)
        assertEquals(Device(id, "测试", "android", true, 7), Devices.open(keys, frame))
        // 中转把这份信息说成另一台设备的，无法通过校验。
        assertThrows(GeneralSecurityException::class.java) {
            Devices.open(keys, JSONObject(frame.toString()).put("dev", "f".repeat(32)))
        }
        val hello = JSONObject(Devices.hello(keys, "abcdefghijklmnopqrstuv", "  我的手机 "))
        assertEquals("hello", hello.getString("t"))
        assertEquals(Device("abcdefghijklmnopqrstuv", "我的手机", "android", false, 0), Devices.open(keys, hello))
        val long = JSONObject(Devices.hello(keys, id, "长".repeat(50)))
        assertEquals(Devices.MAX_NAME, Devices.open(keys, long).name.length)
        val sorted = Devices.sorted(listOf(
            Device("1", "b", "", false, 0), Device("2", "c", "", true, 0), Device("3", "a", "", true, 0)
        ))
        assertEquals(listOf("3", "2", "1"), sorted.map { it.id })
    }

    @Test
    fun keepsTheDeviceListForLater() {
        val devices = listOf(Device("1", "电脑", "windows", true, 5), Device("2", "笔记本", "linux", false, 6))
        // 保存的列表都当作离线，等连上中转再更新。
        assertEquals(devices.map { it.copy(online = false) }, Devices.fromJson(Devices.toJson(devices)))
        assertEquals(emptyList<Device>(), Devices.fromJson(null))
        assertEquals(emptyList<Device>(), Devices.fromJson("not json"))
    }

    @Test
    fun fileMetaNamesItsRecipients() {
        val everyone = FileMeta(1, "a", "b", "x", 0)
        assertFalse(everyone.toJson().contains("\"to\""))
        assertTrue(everyone.isFor("c"))
        val some = everyone.copy(to = listOf("c", "d"))
        assertEquals(some, FileMeta.parse(some.toJson()))
        assertTrue(some.isFor("d"))
        assertFalse(some.isFor("e"))
    }

    @Test
    fun countsChunks() {
        val sizes = listOf(0L, 1L, CHUNK.toLong(), CHUNK + 1L, MAX_FILE)
        assertEquals(listOf(0, 1, 1, 2, 96), sizes.map(::chunkCount))
    }

    @Test
    fun makesNamesSafe() {
        assertEquals("报告 v1.2.pdf", Storage.safeName("报告 v1.2.pdf"))
        assertEquals("passwd", Storage.safeName("../../etc/passwd"))
        assertEquals("a.exe", Storage.safeName("C:\\Windows\\a.exe"))
        assertEquals("a_b_.txt", Storage.safeName("a:b?.txt"))
        assertEquals("file", Storage.safeName(".."))
        // 不让文件名显示成别的样子。
        assertEquals("photo_gpj.exe", Storage.safeName("photo\u202Egpj.exe"))
        assertEquals("长".repeat(60) + ".txt", Storage.safeName("长".repeat(200) + ".txt"))
    }

    @Test
    fun cleansNamesFromOtherDevices() {
        assertEquals("办公室电脑", cleanName("  办公室电脑  "))
        assertEquals("a[31mbcd", cleanName("a\u001b[31mb\r\nc\u202Ed"))
        assertEquals(Devices.MAX_NAME, cleanName("长".repeat(100)).length)
        val meta = FileMeta(1, "手机\u0007", "b", "x", 0)
        assertEquals("手机", FileMeta.parse(meta.toJson()).device)
    }

    @Test
    fun recognizesClipboardLogs() {
        val app = "dev.clipsync.app"
        val change = "         1797636159.331  3527  5533 E ClipboardService: Denying clipboard access to $app, " +
            "application is not in focus nor is it a system service for user 0"
        assertEquals(1_797_636_159_331, LogcatWatcher.logTime(change))
        assertNull(LogcatWatcher.logTime("--------- beginning of system"))
        assertTrue(LogcatWatcher.isClipboardChange(change, app))
        assertFalse(LogcatWatcher.isClipboardChange(change.replace(app, "$app.other"), app))
        val start = "1797636363.918  3527  4367 I ActivityTaskManager: START u0 {cmp=$app/.SendActivity} from $app, x"
        assertFalse(LogcatWatcher.isClipboardChange(start, app))
    }

    @Test
    fun checksIdsAndSharedAddresses() {
        assertTrue(isId(id))
        for (bad in listOf("", id.dropLast(1), id.uppercase(), "../../../../../../../../../../ab")) {
            assertFalse(bad, isId(bad))
        }
        val app = "dev.clipsync.app"
        assertTrue(isShareable("content", "com.android.providers.media.documents", app))
        assertTrue(isShareable("content", "media", app))
        assertFalse(isShareable("file", null, app))
        assertFalse(isShareable(null, null, app))
        assertFalse(isShareable("content", "$app.files", app))
        assertFalse(isShareable("content", "10@$app.files", app))
    }

    @Test
    fun parsesPairingLinks() {
        val good = "clipsync://pair?key=$key&server=https://clip.example.com"
        assertEquals(Pairing("https://clip.example.com", key), Pairing.parse(" $good\n"))
        assertNull(Pairing.parse("clipsync://pair?key=$key&server=http://clip.example.com"))
        assertNull(Pairing.parse("clipsync://pair?key=short&server=https://clip.example.com"))
        assertNull(Pairing.parse("https://clip.example.com"))
    }
}
