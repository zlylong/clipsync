package dev.clipsync.app

import android.app.Activity
import android.app.AlertDialog
import android.content.ClipboardManager
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.OpenableColumns
import android.util.Log
import android.widget.Toast
import java.io.ByteArrayOutputStream
import java.io.IOException
import java.io.InputStream

/**
 * 没有可见界面的发送入口：处理分享、文字选择菜单，以及通知和磁贴。
 * 后两者需要读取剪贴板，必须等窗口获得焦点后系统才允许。
 */
class SendActivity : Activity() {
    private var handled = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        when (intent.action) {
            Intent.ACTION_SEND -> {
                val stream = sharedStream()
                if (stream != null) finishWithStream(stream)
                else finishWith(intent.getCharSequenceExtra(Intent.EXTRA_TEXT), manual = true)
            }
            Intent.ACTION_PROCESS_TEXT ->
                finishWith(intent.getCharSequenceExtra(Intent.EXTRA_PROCESS_TEXT), manual = true)
        }
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus || handled) return
        val auto = intent.getBooleanExtra(EXTRA_AUTO, false)
        val text = getSystemService(ClipboardManager::class.java).readText(skipSensitive = auto)
        finishWith(text, manual = !auto)
    }

    private fun sharedStream(): Uri? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent.getParcelableExtra(Intent.EXTRA_STREAM)
        }

    /** 图片会进入其他设备的剪贴板，其他类型作为文件发送。 */
    private fun finishWithStream(uri: Uri) {
        handled = true
        val problem = try {
            if (!isShareable(uri.scheme, uri.authority, packageName)) throw IOException("not shareable: $uri")
            val image = if (intent.type?.startsWith("image/") == true) readImage(uri) else null
            val info = describe(uri)
            val devices = knownDevices(this)
            when {
                image == null && info.size > MAX_FILE -> R.string.toast_too_big
                devices.isNotEmpty() -> return chooseDevices(devices, info.name) {
                    send(uri, image, info, it)
                }
                // 不知道有哪些设备（中转不支持，或者还没有其他设备）时，与以前一样发给所有设备。
                else -> send(uri, image, info, emptyList())
            }
        } catch (error: IOException) {
            Log.w("ClipSync", "cannot read the shared file", error)
            R.string.toast_unreadable
        } catch (error: SecurityException) {
            Log.w("ClipSync", "cannot read the shared file", error)
            R.string.toast_unreadable
        }
        if (problem != null) Toast.makeText(this, problem, Toast.LENGTH_SHORT).show()
        finish()
    }

    /** 电脑端只认识 PNG 和 JPEG，其他格式先转换；无法识别或过大时返回 null。 */
    private fun readImage(uri: Uri): ByteArray? {
        val info = describe(uri)
        if (info.size > MAX_IMAGE) return null
        val data = open(uri).use { it.readBytes() }
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(data, 0, data.size, bounds)
        if (bounds.outMimeType == "image/png" || bounds.outMimeType == "image/jpeg") return data
        val bitmap = BitmapFactory.decodeByteArray(data, 0, data.size) ?: return null
        return ByteArrayOutputStream().also { bitmap.compress(Bitmap.CompressFormat.PNG, 100, it) }.toByteArray()
    }

    /** 问用户发给哪台设备，选好后用 [send] 发送。 */
    private fun chooseDevices(devices: List<Device>, name: String, send: (to: List<String>) -> Int?) {
        val labels = devices.map { describeDevice(this, it) } + getString(R.string.all_devices)
        AlertDialog.Builder(this, android.R.style.Theme_Material_Light_Dialog_Alert)
            .setTitle(getString(R.string.send_to_title, name))
            .setItems(labels.toTypedArray()) { _, which ->
                val to = if (which < devices.size) listOf(devices[which].id) else emptyList()
                val problem = try {
                    send(to)
                } catch (error: IOException) {
                    Log.w("ClipSync", "cannot read the shared file", error)
                    R.string.toast_unreadable
                } catch (error: SecurityException) {
                    Log.w("ClipSync", "cannot read the shared file", error)
                    R.string.toast_unreadable
                }
                if (problem != null) Toast.makeText(this, problem, Toast.LENGTH_SHORT).show()
                finish()
            }
            .setOnCancelListener { finish() }
            .show()
    }

    /** 图片进入接收设备的剪贴板，其他内容作为文件发送。 */
    private fun send(uri: Uri, image: ByteArray?, info: FileInfo, to: List<String>): Int? =
        if (image != null) SyncService.submitImage(this, image, to) else submitFile(uri, info, to)

    private fun submitFile(uri: Uri, info: FileInfo, to: List<String>): Int? {
        // 读取权限随本界面授予，但已经打开的流在界面关闭后仍可继续读取。
        val stream = open(uri)
        val problem = SyncService.submitFile(this, info.name, info.size, stream, to)
        if (problem != null) stream.close()
        return problem
    }

    private class FileInfo(val name: String, val size: Long)

    private fun describe(uri: Uri): FileInfo {
        var name = uri.lastPathSegment ?: "file"
        var size = -1L
        contentResolver.query(uri, null, null, null, null)?.use { cursor ->
            if (cursor.moveToFirst()) {
                val nameColumn = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                val sizeColumn = cursor.getColumnIndex(OpenableColumns.SIZE)
                if (nameColumn >= 0) cursor.getString(nameColumn)?.let { name = it }
                if (sizeColumn >= 0 && !cursor.isNull(sizeColumn)) size = cursor.getLong(sizeColumn)
            }
        }
        if (size < 0) size = contentResolver.openAssetFileDescriptor(uri, "r")?.use { it.length } ?: -1
        if (size < 0) throw IOException("unknown size")
        return FileInfo(name, size)
    }

    private fun open(uri: Uri): InputStream =
        contentResolver.openInputStream(uri) ?: throw IOException("cannot open $uri")

    private fun finishWith(text: CharSequence?, manual: Boolean) {
        handled = true
        val problem =
            if (text.isNullOrEmpty()) R.string.toast_empty
            else SyncService.submit(this, text.toString(), manual)
        if (problem != null && manual) Toast.makeText(this, problem, Toast.LENGTH_SHORT).show()
        finish()
    }

    companion object {
        const val EXTRA_AUTO = "auto"

        /** 图片需要整个读入内存，更大的作为文件发送。 */
        private const val MAX_IMAGE = 30_000_000L
    }
}
