package dev.clipsync.app

import java.security.GeneralSecurityException
import java.security.SecureRandom
import java.util.Base64
import javax.crypto.Cipher
import javax.crypto.Mac
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec
import org.json.JSONArray
import org.json.JSONObject

/** 与 Worker 的 MAX_FRAME 一致。 */
const val MAX_FRAME = 1_000_000

/** 加密部分，必须与 Rust 端的 protocol.rs 保持一致；两边的单元测试使用同一组向量。 */
class Keys(key: ByteArray) {
    /** 连接中转时使用的令牌；无法由它反推出加密密钥。 */
    val auth: String
    private val enc: SecretKeySpec

    init {
        require(key.size == 32)
        val prk = hmac("clipsync/v1".toByteArray(), key)
        auth = encode(expand(prk, "auth"))
        enc = SecretKeySpec(expand(prk, "enc"), "AES")
    }

    fun encrypt(id: String, nonce: ByteArray, plain: ByteArray): ByteArray =
        cipher(Cipher.ENCRYPT_MODE, id, nonce).doFinal(plain)

    /** 内容被篡改或密钥不符时抛出 GeneralSecurityException。 */
    fun decrypt(id: String, nonce: ByteArray, sealed: ByteArray): ByteArray =
        cipher(Cipher.DECRYPT_MODE, id, nonce).doFinal(sealed)

    /** 加密一块数据，nonce 放在密文之前。[label] 说明它的用途和位置，解密时必须相同。 */
    fun sealBytes(label: String, plain: ByteArray): ByteArray {
        val nonce = random(NONCE)
        return nonce + encrypt(label, nonce, plain)
    }

    fun openBytes(label: String, sealed: ByteArray): ByteArray {
        if (sealed.size < NONCE) throw GeneralSecurityException("truncated data")
        return cipher(Cipher.DECRYPT_MODE, label, sealed.copyOf(NONCE)).doFinal(sealed, NONCE, sealed.size - NONCE)
    }

    private fun cipher(mode: Int, id: String, nonce: ByteArray): Cipher =
        Cipher.getInstance("AES/GCM/NoPadding").apply {
            init(mode, enc, GCMParameterSpec(128, nonce))
            updateAAD(id.toByteArray())
        }

    companion object {
        private const val NONCE = 12

        fun encode(bytes: ByteArray): String =
            Base64.getUrlEncoder().withoutPadding().encodeToString(bytes)

        /** 输入不是合法的 base64url 时抛出 IllegalArgumentException。 */
        fun decode(text: String): ByteArray = Base64.getUrlDecoder().decode(text)

        fun random(size: Int): ByteArray = ByteArray(size).also { SecureRandom().nextBytes(it) }

        private fun hmac(key: ByteArray, data: ByteArray): ByteArray =
            Mac.getInstance("HmacSHA256").run {
                init(SecretKeySpec(key, "HmacSHA256"))
                doFinal(data)
            }

        /** HKDF-Expand。只需 32 字节输出，所以一轮就够。 */
        private fun expand(prk: ByteArray, info: String): ByteArray =
            hmac(prk, info.toByteArray() + 1.toByte())
    }
}

/** 一台其他设备。[seen] 是最后在线的时间；在线时是这次上线的时间。 */
data class Device(val id: String, val name: String, val os: String, val online: Boolean, val seen: Long)

/** 设备信息的加密格式，与 Rust 端的 Keys::hello 和 Keys::open_device 对应。 */
object Devices {
    /** 设备名称最多显示这么多个字符。 */
    const val MAX_NAME = 40

    /** 把设备标识纳入校验，中转无法把一台设备的名称换给另一台。 */
    fun label(dev: String) = "$dev/device"

    /** 本机的信息，连接中转后发送。名称加密，中转只看到随机标识。 */
    fun hello(keys: Keys, dev: String, name: String): String {
        val nonce = Keys.random(12)
        val plain = JSONObject().put("name", name).put("os", "android").toString()
        return JSONObject()
            .put("t", "hello")
            .put("dev", dev)
            .put("n", Keys.encode(nonce))
            .put("c", Keys.encode(keys.encrypt(label(dev), nonce, plain.toByteArray())))
            .toString()
    }

    /** 解不开时抛出 GeneralSecurityException，格式不对时抛出 JSONException 或 IllegalArgumentException。 */
    fun open(keys: Keys, frame: JSONObject): Device {
        val dev = frame.getString("dev")
        val plain = keys.decrypt(label(dev), Keys.decode(frame.getString("n")), Keys.decode(frame.getString("c")))
        val info = JSONObject(String(plain))
        val name = cleanName(info.getString("name"))
        return Device(dev, name, info.optString("os"), frame.optBoolean("online"), frame.optLong("seen"))
    }

    /** 保存在本机的设备列表，供同步服务尚未连上中转时选择。 */
    fun toJson(devices: List<Device>): String = JSONArray(
        devices.map { JSONObject().put("id", it.id).put("name", it.name).put("os", it.os).put("seen", it.seen) }
    ).toString()

    /** 保存的列表不知道现在谁在线，都当作离线。格式不对时返回空列表。 */
    fun fromJson(text: String?): List<Device> = try {
        val array = JSONArray(text ?: return emptyList())
        (0 until array.length()).map {
            array.getJSONObject(it).run { Device(getString("id"), getString("name"), optString("os"), false, optLong("seen")) }
        }
    } catch (_: org.json.JSONException) {
        emptyList()
    }

    /** 在线的在前，再按名称排列。 */
    fun sorted(devices: Collection<Device>): List<Device> =
        devices.sortedWith(compareByDescending<Device> { it.online }.thenBy { it.name })
}

/** 其他设备提供的名称会出现在界面和通知中：去掉控制字符，并限制长度。与 Rust 端的 clean_name 对应。 */
fun cleanName(name: String): String {
    val visible = name.filterNot { it.isISOControl() || isDirectionMark(it) }.trim()
    val length = minOf(Devices.MAX_NAME, visible.codePointCount(0, visible.length))
    return visible.take(visible.offsetByCodePoints(0, length))
}

/** 改变文字方向的不可见字符。它能让名称显示得与实际不同，例如把“gpj.exe”显示成“exe.jpg”。 */
fun isDirectionMark(char: Char): Boolean =
    char == '\u061C' || char == '\u200E' || char == '\u200F' || char in '\u202A'..'\u202E' || char in '\u2066'..'\u2069'

private val ID = Regex("[0-9a-f]{32}")

/** 消息和文件的 ID 会用在下载地址和临时文件名中，所以收到时要检查。 */
fun isId(text: String): Boolean = ID.matches(text)

/**
 * 其他应用请本应用发送的地址是否可以接受。只接受其他应用提供的内容：
 * file:// 之类的地址会以本应用的身份读取，可能指向本应用自己的数据（其中有密钥）。
 */
fun isShareable(scheme: String?, authority: String?, packageName: String): Boolean =
    scheme == "content" && authority?.substringAfterLast('@')?.startsWith("$packageName.") != true

data class Pairing(val server: String, val key: String) {
    companion object {
        private val SERVER = Regex("https://[A-Za-z0-9.-]+(:[0-9]{1,5})?")

        /** 解析 clipsync://pair?key=…&server=…，无效时返回 null。 */
        fun parse(link: String): Pairing? {
            val text = link.trim()
            if (!text.startsWith("clipsync://pair?")) return null
            val fields = text.substringAfter('?').split('&').associate {
                it.substringBefore('=') to it.substringAfter('=', "")
            }
            val server = fields["server"]?.takeIf { SERVER.matches(it) } ?: return null
            val key = fields["key"] ?: return null
            val size = try {
                Keys.decode(key).size
            } catch (_: IllegalArgumentException) {
                return null
            }
            return if (size == 32) Pairing(server, key) else null
        }
    }
}
