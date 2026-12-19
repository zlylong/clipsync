package dev.clipsync.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.os.Handler
import android.os.Looper
import android.util.Log
import java.io.File
import java.io.IOException
import java.security.MessageDigest
import java.util.concurrent.TimeUnit
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import org.json.JSONException
import org.json.JSONObject

/** 一个新版本，内容来自发布时由 scripts/clients.py 生成的文件。[tag] 是所在的发布页。 */
data class Release(val version: String, val tag: String, val sha256: String) {
    fun isNewerThan(current: String): Boolean {
        val (ours, theirs) = parts(current) to parts(version)
        for (index in theirs.indices) {
            if (theirs[index] != ours[index]) return theirs[index] > ours[index]
        }
        return false
    }

    fun toJson(): String =
        JSONObject().put("version", version).put("tag", tag)
            .put("files", JSONObject().put(Updater.APK, sha256)).toString()

    companion object {
        /** 内容无法识别，或者其中没有 APK 时抛出 JSONException。 */
        fun parse(text: String): Release = JSONObject(text).run {
            val version = getString("version")
            parts(version)
            // 标签会用在下载地址中，所以只接受固定的写法。
            val tag = getString("tag")
            if (tag != "v$version" && tag != "android-v$version") throw JSONException("bad tag $tag")
            Release(version, tag, getJSONObject("files").getString(Updater.APK))
        }

        /** 只接受“数字.数字.数字”。 */
        private fun parts(version: String): List<Int> {
            if (!Regex("""\d{1,9}\.\d{1,9}\.\d{1,9}""").matches(version)) throw JSONException("bad version $version")
            return version.split('.').map(String::toInt)
        }
    }
}

/**
 * 检查新版本，下载后交给系统的安装界面。与 Rust 端的 update.rs 对应。
 * 系统只接受签名相同的安装包，这里再按 SHA-256 校验下载是否完整。状态只在主线程访问。
 */
object Updater {
    enum class Work { NONE, CHECKING, DOWNLOADING }

    const val APK = "clipsync-android.apk"
    private const val RELEASES = "https://github.com/zlylong/clipsync/releases"
    private const val TAG = "ClipSync"
    private const val CHANNEL = "updates"
    private const val NOTIFICATION_ID = 4
    private const val CHECK_EVERY = 24 * 3600_000L
    private const val RETRY_AFTER = 6 * 3600_000L

    var listener: (() -> Unit)? = null
    var work = Work.NONE
        private set
    var percent = 0
        private set

    /** 已下载完、等待打开安装界面的文件。 */
    private var downloaded: File? = null

    private val main = Handler(Looper.getMainLooper())
    private val http by lazy {
        OkHttpClient.Builder()
            .connectTimeout(15, TimeUnit.SECONDS)
            .callTimeout(10, TimeUnit.MINUTES)
            .build()
    }

    fun currentVersion(context: Context): String =
        context.packageManager.getPackageInfo(context.packageName, 0).versionName.orEmpty()

    /** 可以更新到的版本。更新完成后，之前保存的版本不再比当前的新。 */
    fun available(context: Context): Release? = try {
        Prefs(context).release?.let(Release::parse)?.takeIf { it.isNewerThan(currentVersion(context)) }
    } catch (_: JSONException) {
        null
    }

    /** 距上次检查满一天时检查一次，发现新版本时发出通知。 */
    fun checkIfDue(context: Context) {
        val prefs = Prefs(context)
        val now = System.currentTimeMillis()
        // 系统时间被调回过去时也要能继续检查。
        if (!prefs.updates || work != Work.NONE || now in prefs.nextCheck - CHECK_EVERY until prefs.nextCheck) return
        prefs.nextCheck = now + RETRY_AFTER
        check(context) { release ->
            prefs.nextCheck = now + CHECK_EVERY
            if (release != null && prefs.notifiedVersion != release.version) {
                prefs.notifiedVersion = release.version
                if (listener == null) notify(context, release)
            }
        }
    }

    /** [done] 得到新版本；已是最新时得到 null。 */
    fun check(context: Context, failed: () -> Unit = {}, done: (Release?) -> Unit) {
        val app = context.applicationContext
        run(Work.CHECKING, failed) {
            val text = get(app, "$RELEASES/download/updates/android.json") { it.body?.string().orEmpty() }
            val release = Release.parse(text)
            return@run {
                Prefs(app).release = release.toJson()
                done(available(app))
            }
        }
    }

    /** 下载完成后由 [takeDownloaded] 取走。 */
    fun download(context: Context, release: Release, failed: () -> Unit) {
        val app = context.applicationContext
        percent = 0
        run(Work.DOWNLOADING, failed) {
            val folder = folder(app)
            folder.deleteRecursively()
            folder.mkdirs()
            val file = File(folder, "clipsync-${release.version}.apk")
            val digest = MessageDigest.getInstance("SHA-256")
            get(app, "$RELEASES/download/${release.tag}/$APK") { response ->
                val body = response.body ?: throw IOException("empty response")
                val size = body.contentLength()
                var received = 0L
                val buffer = ByteArray(64 * 1024)
                file.outputStream().use { output ->
                    val input = body.byteStream()
                    while (true) {
                        val count = input.read(buffer)
                        if (count < 0) break
                        output.write(buffer, 0, count)
                        digest.update(buffer, 0, count)
                        received += count
                        if (size > 0) report((received * 100 / size).toInt())
                    }
                }
            }
            if (digest.digest().joinToString("") { "%02x".format(it) } != release.sha256) {
                folder.deleteRecursively()
                throw IOException("checksum mismatch")
            }
            return@run { downloaded = file }
        }
    }

    /** 打开系统安装界面的 Intent；没有等待安装的文件时返回 null。 */
    fun takeDownloaded(context: Context): Intent? {
        val file = downloaded ?: return null
        downloaded = null
        return Intent(Intent.ACTION_VIEW)
            .setDataAndType(Storage.share(context, file), "application/vnd.android.package-archive")
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    }

    /** 更新完成后不再需要安装包和通知。 */
    fun cleanUp(context: Context) {
        folder(context).deleteRecursively()
        context.getSystemService(NotificationManager::class.java).cancel(NOTIFICATION_ID)
    }

    private fun folder(context: Context) = File(context.cacheDir, "updates")

    /** 在后台线程中执行 [task]，再在主线程执行它返回的函数。 */
    private fun run(kind: Work, failed: () -> Unit, task: () -> (() -> Unit)) {
        if (work != Work.NONE) return
        work = kind
        listener?.invoke()
        Thread {
            val finish = try {
                task()
            } catch (error: IOException) {
                Log.w(TAG, "update failed", error)
                failed
            } catch (error: JSONException) {
                Log.w(TAG, "update failed", error)
                failed
            }
            main.post {
                work = Work.NONE
                finish()
                listener?.invoke()
            }
        }.start()
    }

    private fun report(value: Int) {
        main.post {
            if (value == percent) return@post
            percent = value
            listener?.invoke()
        }
    }

    private fun <T> get(context: Context, url: String, read: (Response) -> T): T {
        val request = Request.Builder().url(url).header("User-Agent", "clipsync/${currentVersion(context)}").build()
        return http.newCall(request).execute().use { response ->
            if (!response.isSuccessful) throw IOException("HTTP ${response.code}")
            read(response)
        }
    }

    private fun notify(context: Context, release: Release) {
        val manager = context.getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL, context.getString(R.string.channel_updates), NotificationManager.IMPORTANCE_DEFAULT)
        )
        val open = PendingIntent.getActivity(
            context, 0, Intent(context, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE
        )
        manager.notify(
            NOTIFICATION_ID,
            Notification.Builder(context, CHANNEL)
                .setSmallIcon(R.drawable.ic_sync)
                .setContentTitle(context.getString(R.string.update_found, release.version))
                .setContentText(context.getString(R.string.update_open))
                .setContentIntent(open)
                .setAutoCancel(true)
                .build()
        )
    }
}
