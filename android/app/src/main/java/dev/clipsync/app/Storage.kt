package dev.clipsync.app

import android.content.ContentValues
import android.content.Context
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.DocumentsContract
import android.provider.MediaStore
import android.webkit.MimeTypeMap
import androidx.core.content.FileProvider
import java.io.File
import java.io.IOException

/** 把收到的文件保存到用户选择的文件夹；未选择时保存到“下载/ClipSync”。 */
class Storage(private val context: Context) {
    private val resolver = context.contentResolver

    /** 返回可用来打开该文件的地址。 */
    fun save(source: File, name: String): Uri {
        val safe = safeName(name)
        val folder = Prefs(context).folder
        return when {
            folder != null -> saveToTree(Uri.parse(folder), source, safe)
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q -> saveToDownloads(source, safe)
            else -> saveToAppFolder(source, safe)
        }
    }

    /** 重名时由系统自动加上序号。 */
    private fun saveToTree(tree: Uri, source: File, name: String): Uri {
        val folder = DocumentsContract.buildDocumentUriUsingTree(tree, DocumentsContract.getTreeDocumentId(tree))
        val target = try {
            DocumentsContract.createDocument(resolver, folder, mimeType(name), name)
        } catch (error: SecurityException) {
            throw IOException("no access to the folder", error)
        } catch (error: IllegalArgumentException) {
            throw IOException("the folder is gone", error)
        } ?: throw IOException("cannot create the file")
        try {
            copy(source, target)
        } catch (error: IOException) {
            DocumentsContract.deleteDocument(resolver, target)
            throw error
        }
        return target
    }

    private fun saveToDownloads(source: File, name: String): Uri {
        val values = ContentValues().apply {
            put(MediaStore.MediaColumns.DISPLAY_NAME, name)
            put(MediaStore.MediaColumns.MIME_TYPE, mimeType(name))
            put(MediaStore.MediaColumns.RELATIVE_PATH, "${Environment.DIRECTORY_DOWNLOADS}/ClipSync")
            put(MediaStore.MediaColumns.IS_PENDING, 1)
        }
        val target = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
            ?: throw IOException("cannot create the file")
        try {
            copy(source, target)
        } catch (error: IOException) {
            resolver.delete(target, null, null)
            throw error
        }
        resolver.update(target, ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }, null, null)
        return target
    }

    /** Android 9 及以下写入公共目录需要额外权限，因此默认放在应用自己的目录。 */
    private fun saveToAppFolder(source: File, name: String): Uri {
        val folder = context.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS)
            ?: throw IOException("storage is not available")
        val dot = name.lastIndexOf('.').takeIf { it > 0 } ?: name.length
        var target = File(folder, name)
        var number = 1
        while (target.exists()) target = File(folder, "${name.take(dot)} (${number++})${name.drop(dot)}")
        source.copyTo(target)
        return share(context, target)
    }

    private fun copy(source: File, target: Uri) {
        val output = resolver.openOutputStream(target) ?: throw IOException("cannot open the file")
        output.use { stream -> source.inputStream().use { it.copyTo(stream) } }
    }

    companion object {
        fun mimeType(name: String): String =
            MimeTypeMap.getSingleton().getMimeTypeFromExtension(name.substringAfterLast('.', "").lowercase())
                ?: "application/octet-stream"

        /** 让其他应用可以读取本应用目录中的文件。 */
        fun share(context: Context, file: File): Uri =
            FileProvider.getUriForFile(context, "${context.packageName}.files", file)

        /** 对方提供的文件名不可信：去掉路径，并替换不允许的字符。 */
        fun safeName(name: String): String {
            val clean = name.substringAfterLast('/').substringAfterLast('\\')
                .map { if (it.isISOControl() || isDirectionMark(it) || it in "<>:\"|?*") '_' else it }
                .joinToString("")
                .trim()
                .trimEnd('.', ' ')
            if (clean.isEmpty()) return "file"
            val dot = clean.lastIndexOf('.').takeIf { it > 0 && clean.length - it <= 20 } ?: clean.length
            return clean.take(dot).take(60) + clean.drop(dot)
        }
    }
}
