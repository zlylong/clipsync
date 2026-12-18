package dev.clipsync.app

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.os.SystemClock
import android.provider.Settings
import android.util.Log
import java.io.IOException
import kotlin.concurrent.thread

/**
 * 自动发送（实验性）。后台应用读不到剪贴板，但每当其内容变化，系统会为已注册的监听器
 * 写一条“拒绝访问”日志。观察到该日志时，短暂打开透明的 SendActivity 来读取。
 *
 * 需要用户用 adb 授予 READ_LOGS，并允许显示在其他应用上层；未授予时什么也不做。
 *
 * 从 Android 13 起，每次开始读取日志还要由用户在弹窗中批准。只有本应用处于最前台时才会弹窗，
 * 否则系统直接拒绝，且不通知应用：进程照常运行，只是读不到其他应用的日志。
 * 因此只在前台时请求，并以真正读到系统日志作为生效的依据。
 *
 * 两个回调都在后台线程执行。
 */
class LogcatWatcher(
    private val context: Context,
    private val onActiveChanged: (Boolean) -> Unit,
    private val onClipboardChanged: () -> Unit,
) {
    @Volatile
    private var process: Process? = null

    @Volatile
    private var active = false

    /** 服务启动时调用。 */
    fun start(inForeground: Boolean) {
        if (inForeground || !NEEDS_APPROVAL) launch()
    }

    /** 本应用回到前台时调用；尚未生效就再次请求。 */
    fun retry() {
        val recent = process != null && SystemClock.elapsedRealtime() - requestedAt < DECISION_LIFETIME
        if (!active && !recent) launch()
    }

    fun stop() {
        process?.destroy()
        process = null
        active = false
    }

    private fun launch() {
        stop()
        if (!isAllowed(context)) return
        requestedAt = SystemClock.elapsedRealtime()
        val now = System.currentTimeMillis()
        val started = try {
            // 系统打开任何界面（包括上述弹窗）都会写 ActivityTaskManager 日志，
            // 从几分钟前读起，批准后便能立即确认生效。
            ProcessBuilder(
                "logcat", "-v", "epoch", "-T", "${(now - LOOK_BACK) / 1000}.000",
                "$CLIPBOARD_TAG:E", "ActivityTaskManager:I", "*:S",
            ).redirectErrorStream(true).start()
        } catch (error: IOException) {
            Log.w("ClipSync", "cannot start logcat", error)
            return
        }
        process = started
        thread(name = "logcat-watcher", isDaemon = true) {
            try {
                started.inputStream.bufferedReader().forEachLine { line ->
                    val time = logTime(line)
                    if (time != null && process === started) {
                        if (!active) {
                            active = true
                            onActiveChanged(true)
                        }
                        if (time >= now && isClipboardChange(line, context.packageName)) onClipboardChanged()
                    }
                }
            } catch (_: IOException) {
                // stop() 结束了 logcat 进程。
            }
            if (process === started) {
                process = null
                active = false
                onActiveChanged(false)
            }
        }
    }

    companion object {
        private val NEEDS_APPROVAL = Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU
        private const val CLIPBOARD_TAG = "ClipboardService"
        private const val LOOK_BACK = 300_000L

        /** 系统把批准或拒绝的结果保留一分钟，其间再次请求不会弹窗。 */
        private const val DECISION_LIFETIME = 61_000L
        private var requestedAt = 0L

        fun isAllowed(context: Context): Boolean =
            context.checkSelfPermission(Manifest.permission.READ_LOGS) == PackageManager.PERMISSION_GRANTED &&
                Settings.canDrawOverlays(context)

        /** 一行日志的时间（毫秒）；不是日志行时返回 null。格式为“  1700000000.123  进程 线程 级别 标签: 内容”。 */
        fun logTime(line: String): Long? {
            val (seconds, millis) = LOG_TIME.find(line)?.destructured ?: return null
            return seconds.toLong() * 1000 + millis.toLong()
        }

        private val LOG_TIME = Regex("""^\s*(\d{9,11})\.(\d{3})\s""")

        /** 其他日志中也会出现本应用的包名，所以要同时检查标签。 */
        fun isClipboardChange(line: String, packageName: String): Boolean {
            val message = line.substringAfter(" E $CLIPBOARD_TAG: ", "")
            return "$packageName," in message
        }
    }
}
