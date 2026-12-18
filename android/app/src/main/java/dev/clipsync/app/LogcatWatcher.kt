package dev.clipsync.app

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.provider.Settings
import android.util.Log
import java.io.IOException
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import kotlin.concurrent.thread

/**
 * 自动发送（实验性）。后台应用读不到剪贴板，但每当其内容变化，系统会为已注册的监听器
 * 写一条“拒绝访问”日志。观察到该日志时，短暂打开透明的 SendActivity 来读取。
 *
 * 需要用户用 adb 授予 READ_LOGS，并允许显示在其他应用上层；未授予时什么也不做。
 */
class LogcatWatcher(private val context: Context, private val onClipboardChanged: () -> Unit) {
    @Volatile
    private var process: Process? = null

    fun start() {
        if (!isAllowed(context)) return
        val since = SimpleDateFormat("MM-dd HH:mm:ss.SSS", Locale.US).format(Date())
        val started = try {
            ProcessBuilder("logcat", "-T", since, "ClipboardService:E", "*:S")
                .redirectErrorStream(true)
                .start()
        } catch (error: IOException) {
            Log.w("ClipSync", "cannot start logcat", error)
            return
        }
        process = started
        thread(name = "logcat-watcher", isDaemon = true) {
            try {
                started.inputStream.bufferedReader().forEachLine { line ->
                    if (line.contains(context.packageName)) onClipboardChanged()
                }
            } catch (_: IOException) {
                // stop() 结束了 logcat 进程。
            }
        }
    }

    fun stop() {
        process?.destroy()
        process = null
    }

    companion object {
        fun isAllowed(context: Context): Boolean =
            context.checkSelfPermission(Manifest.permission.READ_LOGS) == PackageManager.PERMISSION_GRANTED &&
                Settings.canDrawOverlays(context)
    }
}
