package dev.clipsync.app

import java.security.GeneralSecurityException
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Test

/** 向量与 client/src/protocol.rs 中的测试完全相同。 */
class ProtocolTest {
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
    fun parsesPairingLinks() {
        val good = "clipsync://pair?key=$key&server=https://clip.example.com"
        assertEquals(Pairing("https://clip.example.com", key), Pairing.parse(" $good\n"))
        assertNull(Pairing.parse("clipsync://pair?key=$key&server=http://clip.example.com"))
        assertNull(Pairing.parse("clipsync://pair?key=short&server=https://clip.example.com"))
        assertNull(Pairing.parse("https://clip.example.com"))
    }
}
