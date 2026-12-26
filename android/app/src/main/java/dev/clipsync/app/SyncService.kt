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
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.widget.Toast
import java.io.ByteArrayInputStream
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.security.GeneralSecurityException
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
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

    /** 自动发送是否真正生效，见 [LogcatWatcher]。 */
    var autoSend = false
        set(value) {
            field = value
            listener?.invoke()
        }

    /** 其他设备，不含本机。中转不支持设备列表时为空。 */
    var devices: List<Device> = emptyList()
        set(value) {
            field = value
            listener?.invoke()
        }

    /** 主界面是否拥有焦点；变为真时通知同步服务。 */
    var foreground = false
        set(value) {
            field = value
            if (value) onForeground?.invoke()
        }
    var onForeground: (() -> Unit)? = null
}

/** 保持与中转的连接。除网络回调和文件传输外，所有逻辑都在主线程执行，因此无需加锁。 */
class SyncService : Service() {
    /** [announce] 为真时，有结果后还要告诉用户。 */
    private class Pending(val id: String, val frame: String, val ts: Long, var announce: Boolean)

    private val main = Handler(Looper.getMainLooper())
    private val http = OkHttpClient.Builder()
        .connectTimeout(15, TimeUnit.SECONDS)
        .pingInterval(50, TimeUnit.SECONDS)
        .build()

    /** 文件逐个传输，结果交回主线程处理。 */
    private val transfers = Executors.newSingleThreadExecutor()
    private var files: FileTransfer? = null
    private val downloading = mutableSetOf<String>()

    private lateinit var prefs: Prefs
    private lateinit var clipboard: ClipboardManager
    private lateinit var connectivity: ConnectivityManager
    private lateinit var watcher: LogcatWatcher

    private var server = ""
    private var keys: Keys? = null
    private var socket: WebSocket? = null
    private var connected = false

    /** 已连接，并且已处理完中转补发的内容。 */
    private var ready = false
    private var backoff = MIN_BACKOFF
    private var network: Network? = null

    private var lastText: String? = null
    private var lastWriteAt = -ECHO_WINDOW
    private var lastLaunchAt = -ECHO_WINDOW
    private val seen = ArrayDeque<String>()
    private var pending: Pending? = null
    private var sentId: String? = null

    private val reconnect = Runnable { connect() }
    private val ackTimeout = Runnable { onDisconnected("no ack") }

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
            Updater.checkIfDue(this@SyncService)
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
            val derived = Keys(Keys.decode(it.key))
            keys = derived
            files = FileTransfer(server, derived)
        }
        getSystemService(NotificationManager::class.java).createNotificationChannels(
            listOf(
                NotificationChannel(CHANNEL, getString(R.string.channel_name), NotificationManager.IMPORTANCE_LOW),
                NotificationChannel(FILES, getString(R.string.channel_files), NotificationManager.IMPORTANCE_DEFAULT),
            )
        )
        clipboard.addPrimaryClipChangedListener(clipListener)
        connectivity.registerDefaultNetworkCallback(networkCallback)
        registerReceiver(screenReceiver, IntentFilter(Intent.ACTION_SCREEN_ON))
        watcher = LogcatWatcher(
            this,
            onActiveChanged = { active -> main.post { setAutoSend(active) } },
            onClipboardChanged = { main.post { launchAutoSend() } },
        )
        watcher.start(SyncState.foreground)
        SyncState.onForeground = watcher::retry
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
            when (it) {
                is Outgoing.Text -> offer(it.text, it.manual)
                is Outgoing.Data -> upload(it)
            }
        }
        connect()
        return START_STICKY
    }

    override fun onDestroy() {
        SyncState.onForeground = null
        watcher.stop()
        SyncState.autoSend = false
        unregisterReceiver(screenReceiver)
        connectivity.unregisterNetworkCallback(networkCallback)
        clipboard.removePrimaryClipChangedListener(clipListener)
        dropSocket()
        main.removeCallbacksAndMessages(null)
        http.dispatcher.executorService.shutdown()
        transfers.shutdownNow()
        files?.cancel()
        SyncState.devices = emptyList()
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
        ready = false
        sentId = null
        main.removeCallbacks(ackTimeout)
        old?.cancel()
        // 断开后不再知道其他设备是否在线。
        if (SyncState.devices.any { it.online }) SyncState.devices = SyncState.devices.map { it.copy(online = false) }
    }

    private fun onDisconnected(reason: String) {
        Log.i(TAG, "disconnected: $reason")
        dropSocket()
        announce(R.string.toast_queued)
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
            setStatus(R.string.status_connected)
            // 中转补发的内容总在第一个 pong 之前到达。等到它之后再发送积压的内容，
            // 才能知道其他设备是否已有更新的内容，避免用旧的覆盖新的。
            webSocket.send("ping")
        }

        override fun onMessage(webSocket: WebSocket, text: String) = onMain(webSocket) {
            if (text == "pong") {
                ready = true
                // 内容一直得不到确认时，重连的间隔仍要逐渐加长。
                if (pending == null) backoff = MIN_BACKOFF
                flush()
            } else {
                handle(text)
            }
        }

        override fun onClosing(webSocket: WebSocket, code: Int, reason: String) =
            onMain(webSocket) { onDisconnected("closed $code") }

        override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) =
            onMain(webSocket) { onDisconnected(response?.let { "HTTP ${it.code}" } ?: t.toString()) }
    }

    // ---- 发送 ----

    private fun offer(text: String, manual: Boolean) {
        val keys = keys ?: return
        if (!manual && text == lastText) return

        val now = nextTs()
        val plain = JSONObject().put("ts", now).put("dev", deviceName(this)).put("text", text).toString()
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
        pending = Pending(id, frame, now, manual)
        flush()
        if (!connected) announce(R.string.toast_queued)
    }

    /**
     * 本机新发出的内容的时间，总是晚于已知的所有内容。这样即使各设备的时钟略有出入，
     * 接收方也分得清先后，并且可以一律拒绝更早的内容，包括中转重新发来的旧内容。
     */
    private fun nextTs(): Long = maxOf(System.currentTimeMillis(), prefs.lastTs + 1)

    /** 把手动发送的结果告诉用户，每条只提示一次。 */
    private fun announce(message: Int) {
        val item = pending ?: return
        if (item.announce) toast(message)
        item.announce = false
    }

    /** 未收到确认的内容会保留；迟迟没有确认就重连，然后重发。 */
    private fun flush() {
        val item = pending ?: return
        if (!ready || sentId == item.id || socket?.send(item.frame) != true) return
        sentId = item.id
        main.removeCallbacks(ackTimeout)
        main.postDelayed(ackTimeout, ACK_TIMEOUT + item.frame.length / SLOWEST_UPLOAD)
    }

    /** 其他设备在 [ts] 时复制了新内容：本机更早复制的内容不必再发。 */
    private fun supersede(ts: Long) {
        if (pending.let { it != null && it.ts < ts }) clearPending()
    }

    private fun clearPending() {
        pending = null
        main.removeCallbacks(ackTimeout)
    }

    private fun upload(item: Outgoing.Data) {
        val files = files ?: return
        val ts = if (item.image) nextTs() else System.currentTimeMillis()
        val meta = FileMeta(ts, deviceName(this), prefs.deviceId, item.name, item.size, item.to)
        // 之后补收到的旧内容不应覆盖刚发出的图片。
        if (item.image) {
            prefs.lastTs = meta.ts
            clearPending()
        }
        transfer(item.name, R.string.sending_file) { progress ->
            val result = try {
                item.data.use { files.upload(item.image, meta, it, progress) }
                R.string.toast_sent
            } catch (error: FileTransfer.TooBigException) {
                R.string.toast_too_big
            } catch (error: IOException) {
                Log.w(TAG, "upload failed", error)
                R.string.toast_send_failed
            }
            main.post { toast(result) }
        }
    }

    /** 在传输线程中执行 [work]，期间显示进度通知。 */
    private fun transfer(name: String, title: Int, work: (progress: (Int) -> Unit) -> Unit) {
        val manager = getSystemService(NotificationManager::class.java)
        val builder = Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_sync)
            .setContentTitle(getString(title))
            .setContentText(name)
            .setOngoing(true)
        try {
            transfers.execute {
                try {
                    work { percent -> manager.notify(PROGRESS_ID, builder.setProgress(100, percent, false).build()) }
                } finally {
                    manager.cancel(PROGRESS_ID)
                }
            }
        } catch (_: RejectedExecutionException) {
            // 服务正在停止。
        }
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
            val type = frame.getString("t")
            if (type == "devices" || type == "device") return handleDevices(type, frame)
            val id = frame.getString("id")
            when (type) {
                "ack" -> if (pending?.id == id) {
                    announce(R.string.toast_sent)
                    clearPending()
                    backoff = MIN_BACKOFF
                }
                "clip" -> if (isId(id) && id !in seen) {
                    remember(id)
                    val keys = keys ?: return
                    val plain = keys.decrypt(id, Keys.decode(frame.getString("n")), Keys.decode(frame.getString("c")))
                    val clip = JSONObject(String(plain))
                    supersede(clip.getLong("ts"))
                    apply(clip.getString("text"), clip.getLong("ts"))
                }
                "file", "image" -> {
                    if (!isId(id)) return
                    val keys = keys ?: return
                    val label = FileTransfer.metaLabel(id)
                    val plain = keys.decrypt(label, Keys.decode(frame.getString("n")), Keys.decode(frame.getString("c")))
                    val image = frame.getString("t") == "image"
                    val meta = FileMeta.parse(String(plain))
                    if (image) supersede(meta.ts)
                    receive(id, image, meta)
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

    /** 中转连接后先发来设备列表，之后逐个告知变化。 */
    private fun handleDevices(type: String, frame: JSONObject) {
        val keys = keys ?: return
        if (type == "devices") {
            val list = frame.getJSONArray("list")
            setDevices((0 until list.length()).mapNotNull { openDevice(keys, list.getJSONObject(it)) })
            // 中转支持设备列表，告诉其他设备本机已上线。
            socket?.send(Devices.hello(keys, prefs.deviceId, deviceName(this)))
        } else {
            val device = openDevice(keys, frame) ?: return
            setDevices(SyncState.devices.filter { it.id != device.id } + device)
        }
    }

    private fun setDevices(devices: List<Device>) {
        SyncState.devices = Devices.sorted(devices)
        prefs.devices = SyncState.devices
    }

    /** 本机的信息和解不开的信息都不列出。 */
    private fun openDevice(keys: Keys, frame: JSONObject): Device? {
        if (frame.optString("dev") == prefs.deviceId) return null
        return try {
            Devices.open(keys, frame)
        } catch (error: GeneralSecurityException) {
            Log.w(TAG, "ignored a device")
            null
        } catch (error: JSONException) {
            null
        } catch (error: IllegalArgumentException) {
            null
        }
    }

    private fun receive(id: String, image: Boolean, meta: FileMeta) {
        val files = files ?: return
        // 指定了接收设备的文件，只由它们下载。
        if (!meta.isFor(prefs.deviceId)) return
        if (meta.from == prefs.deviceId || id in downloading || prefs.hasReceived(id)) return
        // 图片若不晚于本机已有的内容，就不覆盖：它可能是补收的，也可能是中转重新发来的。
        if (image && meta.ts <= prefs.lastTs) return
        // 很久以前的文件同样只可能是重新发来的；接收记录中已经没有它，会再保存一份。
        if (!image && meta.ts + MAX_FILE_AGE < System.currentTimeMillis()) return
        downloading += id
        val before = prefs.lastTs
        val name = if (image) getString(R.string.image) else meta.name
        transfer(name, R.string.receiving_file) { progress ->
            val temporary = File(cacheDir, "$id.part")
            try {
                temporary.outputStream().use { files.download(id, meta, it, progress) }
                if (image) {
                    val stored = storeImage(temporary, id)
                    main.post {
                        finished(id)
                        // 下载期间有了更新的内容，就不再覆盖。
                        if (prefs.lastTs == before) applyImage(stored, meta.ts)
                    }
                } else {
                    val saved = Storage(this).save(temporary, meta.name)
                    main.post {
                        finished(id)
                        notifyFile(id, getString(R.string.file_received, meta.device), meta.name, saved)
                    }
                }
            } catch (error: IOException) {
                main.post { failed(id, image, name, error) }
            } catch (error: GeneralSecurityException) {
                main.post { failed(id, image, name, error) }
            } finally {
                temporary.delete()
            }
        }
    }

    private fun finished(id: String) {
        downloading -= id
        prefs.addReceived(id)
    }

    /** 不记入已收到的列表：重连后中转会再次通知，届时重试。 */
    private fun failed(id: String, image: Boolean, name: String, error: Exception) {
        Log.w(TAG, "download failed", error)
        downloading -= id
        // 因停止同步而中止的不算失败。
        if (!image && !transfers.isShutdown) notifyFile(id, getString(R.string.file_failed), name, null)
    }

    /** 剪贴板里只有图片的地址，所以图片要保留到下一张到来。 */
    private fun storeImage(source: File, id: String): File {
        val folder = File(cacheDir, "images")
        folder.deleteRecursively()
        folder.mkdirs()
        return source.copyTo(File(folder, "$id.png"))
    }

    private fun applyImage(image: File, ts: Long) {
        prefs.lastTs = ts
        lastText = null
        clearPending()
        lastWriteAt = SystemClock.elapsedRealtime()
        clipboard.setPrimaryClip(ClipData.newUri(contentResolver, "ClipSync", Storage.share(this, image)))
    }

    private fun apply(text: String, ts: Long) {
        // 不晚于本机已有内容的不覆盖：它可能是补收的，也可能是中转重新发来的旧内容。
        if (ts <= prefs.lastTs) return
        prefs.lastTs = ts
        if (text == lastText) return
        lastText = text
        clearPending()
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

    private fun setAutoSend(active: Boolean) {
        SyncState.autoSend = active
        setStatus(SyncState.status)
    }

    private fun notification(status: Int): Notification {
        val open = activityIntent(0, Intent(this, MainActivity::class.java))
        val send = activityIntent(
            1,
            Intent(this, SendActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        )
        val autoSendPaused = LogcatWatcher.isAllowed(this) && !SyncState.autoSend
        val icon = android.graphics.drawable.Icon.createWithResource(this, R.drawable.ic_sync)
        return Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_sync)
            .setContentTitle(getString(status))
            .setContentText(if (autoSendPaused) getString(R.string.auto_paused) else null)
            .setContentIntent(open)
            .setOngoing(true)
            .addAction(Notification.Action.Builder(icon, getString(R.string.tile_label), send).build())
            .build()
    }

    /** 收到或未能收到文件时的通知；点按可打开文件。 */
    private fun notifyFile(id: String, title: String, name: String, file: Uri?) {
        val builder = Notification.Builder(this, FILES)
            .setSmallIcon(R.drawable.ic_sync)
            .setContentTitle(title)
            .setContentText(name)
            .setAutoCancel(true)
        if (file != null) {
            val view = Intent(Intent.ACTION_VIEW)
                .setDataAndType(file, Storage.mimeType(name))
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            builder.setContentIntent(activityIntent(id.hashCode(), Intent.createChooser(view, null)))
        }
        getSystemService(NotificationManager::class.java).notify(id, FILE_ID, builder.build())
    }

    private fun activityIntent(code: Int, intent: Intent): PendingIntent =
        PendingIntent.getActivity(
            this, code, intent, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

    private fun toast(message: Int) = Toast.makeText(this, message, Toast.LENGTH_SHORT).show()

    private sealed interface Outgoing {
        class Text(val text: String, val manual: Boolean) : Outgoing
        class Data(
            val image: Boolean,
            val name: String,
            val size: Long,
            val data: InputStream,
            val to: List<String> = emptyList(),
        ) : Outgoing
    }

    companion object {
        private const val TAG = "ClipSync"
        private const val CHANNEL = "sync"
        private const val FILES = "files"
        private const val NOTIFICATION_ID = 1
        private const val PROGRESS_ID = 2
        private const val FILE_ID = 3
        private const val MIN_BACKOFF = 1_000L
        private const val MAX_BACKOFF = 60_000L

        /** 发出内容后这么久没有得到中转确认，就认为连接已失效。 */
        private const val ACK_TIMEOUT = 5_000L

        /** 内容较大时，按这个速度（字节每毫秒）再多等一些时间。 */
        private const val SLOWEST_UPLOAD = 20
        private const val ECHO_WINDOW = 1_500L
        private const val LAUNCH_GAP = 500L
        private const val SEEN_LIMIT = 64

        /** 文件的密文在中转只保留很短的时间；声称是这么久以前发出的文件不接收。 */
        private const val MAX_FILE_AGE = 7 * 24 * 3600_000L

        /** 同一进程内传递，避免大文本超出 Intent 的大小限制。只在主线程访问。 */
        private var outbox: Outgoing? = null

        fun start(context: Context) {
            context.startForegroundService(Intent(context, SyncService::class.java))
        }

        fun stop(context: Context) {
            context.stopService(Intent(context, SyncService::class.java))
        }

        /** 须在本应用处于前台时调用。返回需要提示的错误，成功时返回 null。 */
        fun submit(context: Context, text: String, manual: Boolean): Int? =
            submit(context, Outgoing.Text(text, manual))

        /** 成功时由服务负责关闭 [data]。[to] 是接收设备的标识，为空表示所有设备。 */
        fun submitFile(context: Context, name: String, size: Long, data: InputStream, to: List<String>): Int? =
            submit(context, Outgoing.Data(false, name, size, data, to))

        /** 图片会进入接收设备的剪贴板。[to] 为空表示所有设备。 */
        fun submitImage(context: Context, image: ByteArray, to: List<String>): Int? {
            val name = context.getString(R.string.image)
            return submit(context, Outgoing.Data(true, name, image.size.toLong(), ByteArrayInputStream(image), to))
        }

        private fun submit(context: Context, item: Outgoing): Int? {
            val prefs = Prefs(context)
            if (prefs.pairing == null) return R.string.status_unpaired
            if (!prefs.enabled) return R.string.status_off
            outbox = item
            start(context)
            return null
        }
    }
}
