package dev.clipsync.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.net.ConnectivityManager
import android.net.Network
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.widget.Toast
import java.security.GeneralSecurityException
import java.util.concurrent.TimeUnit
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import org.json.JSONException
import org.json.JSONObject

/** 供界面显示的状态。只在主线程访问。 */
object SyncState {
    var listener: (() -> Unit)? = null
    var status: Int = R.string.status_off
        set(value) {
            field = value
            listener?.invoke()
        }
}

/** 保持与中转的连接。除网络回调外，所有逻辑都在主线程执行，因此无需加锁。 */
class SyncService : Service() {
    private class Pending(val id: String, val frame: String)

    private val main = Handler(Looper.getMainLooper())
    private val http = OkHttpClient.Builder()
        .connectTimeout(15, TimeUnit.SECONDS)
        .pingInterval(50, TimeUnit.SECONDS)
        .build()

    private lateinit var prefs: Prefs
    private lateinit var clipboard: ClipboardManager
    private lateinit var connectivity: ConnectivityManager
    private lateinit var watcher: LogcatWatcher

    private var server = ""
    private var keys: Keys? = null
    private var socket: WebSocket? = null
    private var connected = false
    private var backoff = MIN_BACKOFF
    private var network: Network? = null

    private var lastText: String? = null
    private var lastWriteAt = -ECHO_WINDOW
    private var lastLaunchAt = -ECHO_WINDOW
    private val seen = ArrayDeque<String>()
    private var pending: Pending? = null
    private var sentId: String? = null

    private val reconnect = Runnable { connect() }

    private val clipListener = ClipboardManager.OnPrimaryClipChangedListener {
        // 仅当本应用在前台时系统才会回调；后台的情况见 LogcatWatcher。
        if (!isEcho()) clipboard.readText(skipSensitive = true)?.let { offer(it, manual = false) }
    }

    private val networkCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(available: Network) {
            main.post {
                // 切换网络后旧连接已不可用，不必等心跳超时。
                if (network != null && network != available) dropSocket()
                network = available
                backoff = MIN_BACKOFF
                connect()
            }
        }
    }

    private val screenReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            backoff = MIN_BACKOFF
            connect()
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        prefs = Prefs(this)
        clipboard = getSystemService(ClipboardManager::class.java)
        connectivity = getSystemService(ConnectivityManager::class.java)
        prefs.pairing?.let {
            server = it.server
            keys = Keys(Keys.decode(it.key))
        }
        getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel(CHANNEL, getString(R.string.channel_name), NotificationManager.IMPORTANCE_LOW)
        )
        clipboard.addPrimaryClipChangedListener(clipListener)
        connectivity.registerDefaultNetworkCallback(networkCallback)
        registerReceiver(screenReceiver, IntentFilter(Intent.ACTION_SCREEN_ON))
        watcher = LogcatWatcher(this) { main.post { launchAutoSend() } }
        watcher.start()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        try {
            startForeground(NOTIFICATION_ID, notification(SyncState.status))
        } catch (error: IllegalStateException) {
            // Android 12+ 在某些后台重启场景下不允许进入前台。
            Log.w(TAG, "cannot enter foreground", error)
            stopSelf()
            return START_NOT_STICKY
        }
        if (keys == null || !prefs.enabled) {
            stopSelf()
            return START_NOT_STICKY
        }
        outbox?.let {
            outbox = null
            offer(it.text, it.manual)
        }
        connect()
        return START_STICKY
    }

    override fun onDestroy() {
        watcher.stop()
        unregisterReceiver(screenReceiver)
        connectivity.unregisterNetworkCallback(networkCallback)
        clipboard.removePrimaryClipChangedListener(clipListener)
        dropSocket()
        main.removeCallbacksAndMessages(null)
        http.dispatcher.executorService.shutdown()
        SyncState.status = R.string.status_off
        super.onDestroy()
    }

    // ---- 连接 ----

    private fun connect() {
        val auth = keys?.auth ?: return
        if (socket != null) return
        main.removeCallbacks(reconnect)
        setStatus(R.string.status_connecting)
        val request = Request.Builder()
            .url("$server/ws")
            .header("Authorization", "Bearer $auth")
            .build()
        socket = http.newWebSocket(request, Listener())
    }

    private fun dropSocket() {
        val old = socket
        socket = null
        connected = false
        sentId = null
        old?.cancel()
    }

    private fun onDisconnected(reason: String) {
        Log.i(TAG, "disconnected: $reason")
        dropSocket()
        setStatus(R.string.status_waiting)
        main.removeCallbacks(reconnect)
        main.postDelayed(reconnect, backoff)
        backoff = (backoff * 2).coerceAtMost(MAX_BACKOFF)
    }

    private inner class Listener : WebSocketListener() {
        /** 切到主线程，并忽略已被替换的旧连接的回调。 */
        private fun onMain(source: WebSocket, action: () -> Unit) {
            main.post { if (source === socket) action() }
        }

        override fun onOpen(webSocket: WebSocket, response: Response) = onMain(webSocket) {
            connected = true
            backoff = MIN_BACKOFF
            setStatus(R.string.status_connected)
            flush()
        }

        override fun onMessage(webSocket: WebSocket, text: String) = onMain(webSocket) { handle(text) }

        override fun onClosing(webSocket: WebSocket, code: Int, reason: String) =
            onMain(webSocket) { onDisconnected("closed $code") }

        override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) =
            onMain(webSocket) { onDisconnected(response?.let { "HTTP ${it.code}" } ?: t.toString()) }
    }

    // ---- 发送 ----

    private fun offer(text: String, manual: Boolean) {
        val keys = keys ?: return
        if (!manual && text == lastText) return

        val now = System.currentTimeMillis()
        val plain = JSONObject().put("ts", now).put("dev", Build.MODEL).put("text", text).toString()
        val id = Keys.random(16).joinToString("") { "%02x".format(it) }
        val nonce = Keys.random(12)
        val frame = JSONObject()
            .put("t", "clip")
            .put("id", id)
            .put("n", Keys.encode(nonce))
            .put("c", Keys.encode(keys.encrypt(id, nonce, plain.toByteArray())))
            .toString()
        if (frame.length > MAX_FRAME) {
            toast(R.string.toast_too_big)
            return
        }

        lastText = text
        prefs.lastTs = now
        remember(id)
        pending = Pending(id, frame)
        flush()
        if (manual) toast(if (connected) R.string.toast_sent else R.string.toast_queued)
    }

    /** 未收到确认的内容会保留，重连后重发。 */
    private fun flush() {
        val item = pending ?: return
        if (connected && sentId != item.id && socket?.send(item.frame) == true) sentId = item.id
    }

    private fun launchAutoSend() {
        val now = SystemClock.elapsedRealtime()
        if (isEcho() || now - lastLaunchAt < LAUNCH_GAP) return
        lastLaunchAt = now
        startActivity(
            Intent(this, SendActivity::class.java)
                .putExtra(SendActivity.EXTRA_AUTO, true)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_NO_ANIMATION)
        )
    }

    // ---- 接收 ----

    private fun handle(text: String) {
        try {
            val frame = JSONObject(text)
            val id = frame.getString("id")
            when (frame.getString("t")) {
                "ack" -> if (pending?.id == id) pending = null
                "clip" -> if (id !in seen) {
                    remember(id)
                    val keys = keys ?: return
                    val plain = keys.decrypt(id, Keys.decode(frame.getString("n")), Keys.decode(frame.getString("c")))
                    val clip = JSONObject(String(plain))
                    apply(clip.getString("text"), clip.getLong("ts"), frame.optBoolean("replay"))
                }
            }
        } catch (error: JSONException) {
            Log.w(TAG, "ignored malformed message")
        } catch (error: IllegalArgumentException) {
            Log.w(TAG, "ignored malformed message")
        } catch (error: GeneralSecurityException) {
            Log.w(TAG, "ignored undecryptable message")
        }
    }

    private fun apply(text: String, ts: Long, replay: Boolean) {
        if (replay && ts <= prefs.lastTs) return
        prefs.lastTs = ts
        if (text == lastText) return
        lastText = text
        pending = null
        // 后台读取受限，但写入是允许的。
        lastWriteAt = SystemClock.elapsedRealtime()
        clipboard.setPrimaryClip(ClipData.newPlainText("ClipSync", text))
    }

    /** 刚刚由本服务写入剪贴板所引发的变化，不应再发送出去。 */
    private fun isEcho() = SystemClock.elapsedRealtime() - lastWriteAt < ECHO_WINDOW

    private fun remember(id: String) {
        if (seen.size >= SEEN_LIMIT) seen.removeFirst()
        seen.addLast(id)
    }

    // ---- 通知 ----

    private fun setStatus(status: Int) {
        SyncState.status = status
        getSystemService(NotificationManager::class.java).notify(NOTIFICATION_ID, notification(status))
    }

    private fun notification(status: Int): Notification {
        val open = activityIntent(0, Intent(this, MainActivity::class.java))
        val send = activityIntent(
            1,
            Intent(this, SendActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        )
        val icon = android.graphics.drawable.Icon.createWithResource(this, R.drawable.ic_sync)
        return Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_sync)
            .setContentTitle(getString(status))
            .setContentIntent(open)
            .setOngoing(true)
            .addAction(Notification.Action.Builder(icon, getString(R.string.tile_label), send).build())
            .build()
    }

    private fun activityIntent(code: Int, intent: Intent): PendingIntent =
        PendingIntent.getActivity(
            this, code, intent, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

    private fun toast(message: Int) = Toast.makeText(this, message, Toast.LENGTH_SHORT).show()

    private class Outgoing(val text: String, val manual: Boolean)

    companion object {
        private const val TAG = "ClipSync"
        private const val CHANNEL = "sync"
        private const val NOTIFICATION_ID = 1
        private const val MIN_BACKOFF = 1_000L
        private const val MAX_BACKOFF = 60_000L
        private const val ECHO_WINDOW = 1_500L
        private const val LAUNCH_GAP = 500L
        private const val SEEN_LIMIT = 64

        /** 同一进程内传递，避免大文本超出 Intent 的大小限制。只在主线程访问。 */
        private var outbox: Outgoing? = null

        fun start(context: Context) {
            context.startForegroundService(Intent(context, SyncService::class.java))
        }

        fun stop(context: Context) {
            context.stopService(Intent(context, SyncService::class.java))
        }

        /** 须在本应用处于前台时调用。返回需要提示的错误，成功时返回 null。 */
        fun submit(context: Context, text: String, manual: Boolean): Int? {
            val prefs = Prefs(context)
            if (prefs.pairing == null) return R.string.status_unpaired
            if (!prefs.enabled) return R.string.status_off
            outbox = Outgoing(text, manual)
            start(context)
            return null
        }
    }
}
