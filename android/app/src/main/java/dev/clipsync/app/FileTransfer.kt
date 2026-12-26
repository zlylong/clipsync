package dev.clipsync.app

import java.io.IOException
import java.io.InputStream
import java.io.InterruptedIOException
import java.io.OutputStream
import java.util.concurrent.TimeUnit
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response
import org.json.JSONArray
import org.json.JSONObject

/** 单个文件的上限，取 Cloudflare 免费和 Pro 套餐的请求体上限。 */
const val MAX_FILE = 100_000_000L

/** 文件每块的明文大小。 */
const val CHUNK = 1024 * 1024

fun chunkCount(size: Long): Int = ((size + CHUNK - 1) / CHUNK).toInt()

/** 随文件或图片一起加密的信息。[to] 是接收设备的标识，为空表示所有设备。 */
data class FileMeta(
    val ts: Long,
    val device: String,
    val from: String,
    val name: String,
    val size: Long,
    val to: List<String> = emptyList(),
) {
    fun toJson(): String =
        JSONObject().put("ts", ts).put("dev", device).put("from", from).put("name", name).put("size", size).apply {
            // 发给所有设备时不写这一项，与旧版本相同。
            if (to.isNotEmpty()) put("to", JSONArray(to))
        }.toString()

    /** 指定了接收设备时，只有它们接收。 */
    fun isFor(device: String) = to.isEmpty() || device in to

    companion object {
        fun parse(text: String): FileMeta = JSONObject(text).run {
            val to = optJSONArray("to")?.let { array -> (0 until array.length()).map { array.getString(it) } }
            val device = cleanName(getString("dev"))
            FileMeta(getLong("ts"), device, getString("from"), getString("name"), getLong("size"), to.orEmpty())
        }
    }
}

/**
 * 分块加密后经 HTTP 上传到中转，或从中转下载。与 Rust 端的 files.rs 对应。
 * 上传和下载都会阻塞，不能在主线程调用。
 */
class FileTransfer(private val server: String, private val keys: Keys) {
    private val http = OkHttpClient.Builder()
        .connectTimeout(15, TimeUnit.SECONDS)
        .callTimeout(120, TimeUnit.SECONDS)
        .build()

    fun upload(image: Boolean, meta: FileMeta, data: InputStream, progress: (Int) -> Unit) {
        if (meta.size > MAX_FILE) throw TooBigException()
        val id = Keys.random(16).joinToString("") { "%02x".format(it) }
        val count = chunkCount(meta.size)
        var left = meta.size
        for (index in 0 until count) {
            progress(index * 100 / count)
            val chunk = ByteArray(minOf(left, CHUNK.toLong()).toInt())
            readFully(data, chunk)
            left -= chunk.size
            val sealed = keys.sealBytes(chunkLabel(id, index, count), chunk)
            send("PUT", "$id/$index", sealed.toRequestBody(BINARY))
        }
        val nonce = Keys.random(12)
        val info = JSONObject()
            .put("t", if (image) "image" else "file")
            .put("n", Keys.encode(nonce))
            .put("c", Keys.encode(keys.encrypt(metaLabel(id), nonce, meta.toJson().toByteArray())))
            .put("chunks", count)
        send("POST", id, info.toString().toByteArray().toRequestBody(BINARY))
    }

    fun download(id: String, meta: FileMeta, output: OutputStream, progress: (Int) -> Unit) {
        if (meta.size > MAX_FILE) throw TooBigException()
        val count = chunkCount(meta.size)
        var received = 0L
        for (index in 0 until count) {
            progress(index * 100 / count)
            val chunk = keys.openBytes(chunkLabel(id, index, count), send("GET", "$id/$index", null))
            output.write(chunk)
            received += chunk.size
        }
        if (received != meta.size) throw IOException("incomplete file")
    }

    /** 中止正在进行的请求。 */
    fun cancel() = http.dispatcher.cancelAll()

    /** 网络错误和服务器暂时不可用时重试。 */
    private fun send(method: String, path: String, body: RequestBody?): ByteArray {
        val request = Request.Builder()
            .url("$server/files/$path")
            .header("Authorization", "Bearer ${keys.auth}")
            .method(method, body)
            .build()
        var attempt = 1
        while (true) {
            val failure = try {
                http.newCall(request).execute().use { response ->
                    if (response.isSuccessful) return read(response)
                    if (response.code < 500 && response.code != 429) throw RejectedException("HTTP ${response.code}")
                    IOException("HTTP ${response.code}")
                }
            } catch (error: RejectedException) {
                throw error
            } catch (error: IOException) {
                error
            }
            if (attempt == ATTEMPTS) throw failure
            try {
                Thread.sleep(1000L shl attempt)
            } catch (_: InterruptedException) {
                // 同步服务正在停止。
                throw InterruptedIOException()
            }
            attempt++
        }
    }

    /** 一块密文不会超过这个大小。不设上限的话，中转可以用一个极大的应答把内存占满。 */
    private fun read(response: Response): ByteArray {
        val source = response.body?.source() ?: return ByteArray(0)
        if (source.request(MAX_RESPONSE + 1)) throw RejectedException("response too big")
        return source.readByteArray()
    }

    class TooBigException : IOException("file too big")

    /** 重试也不会成功的错误。 */
    private class RejectedException(message: String) : IOException(message)

    companion object {
        private const val ATTEMPTS = 4
        private const val MAX_RESPONSE = 2L * CHUNK
        private val BINARY = "application/octet-stream".toMediaType()

        fun metaLabel(id: String) = "$id/meta"

        /** 把序号和总块数纳入校验，中转无法调换、删减或拼接各块。 */
        fun chunkLabel(id: String, index: Int, count: Int) = "$id/$index/$count"

        private fun readFully(data: InputStream, buffer: ByteArray) {
            var filled = 0
            while (filled < buffer.size) {
                val read = data.read(buffer, filled, buffer.size - filled)
                if (read < 0) throw IOException("file is shorter than expected")
                filled += read
            }
        }
    }
}
