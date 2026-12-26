package dev.clipsync.app

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.app.AlertDialog
import android.content.ActivityNotFoundException
import android.content.ClipboardManager
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.provider.DocumentsContract
import android.provider.Settings
import android.view.View
import android.widget.Button
import android.widget.EditText
import android.widget.Switch
import android.widget.TextView
import android.widget.Toast
import com.journeyapps.barcodescanner.CaptureActivity

class MainActivity : Activity() {
    private lateinit var prefs: Prefs
    private lateinit var enabled: Switch
    private lateinit var link: EditText

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)
        prefs = Prefs(this)
        enabled = findViewById(R.id.enabled)
        link = findViewById(R.id.link)

        enabled.setOnClickListener { setEnabled(enabled.isChecked) }
        findViewById<Button>(R.id.pair).setOnClickListener { confirmPairing(link.text.toString()) }
        findViewById<Button>(R.id.scan).setOnClickListener { scan() }
        findViewById<Button>(R.id.folder).setOnClickListener { chooseFolder() }
        findViewById<Button>(R.id.send).setOnClickListener { sendClipboard() }
        findViewById<Button>(R.id.battery).setOnClickListener { requestBatteryExemption() }

        findViewById<Button>(R.id.install).setOnClickListener { installUpdate() }
        findViewById<Button>(R.id.update).setOnClickListener { checkForUpdate() }
        findViewById<TextView>(R.id.version).text = getString(R.string.version, Updater.currentVersion(this))
        findViewById<Switch>(R.id.updates).apply {
            isChecked = prefs.updates
            setOnClickListener { prefs.updates = isChecked }
        }

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 0)
        }
        // 旋转屏幕等重建时不再重复处理同一个链接。
        if (savedInstanceState == null) handleLink(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        // 从通知打开时，状态和更新按钮都在最上方。
        findViewById<View>(R.id.page).scrollTo(0, 0)
        handleLink(intent)
    }

    override fun onResume() {
        super.onResume()
        SyncState.listener = ::render
        Updater.listener = ::renderUpdate
        if (prefs.enabled && prefs.pairing != null) SyncService.start(this)
        render()
        renderUpdate()
        Updater.checkIfDue(this)
    }

    override fun onPause() {
        SyncState.listener = null
        Updater.listener = null
        super.onPause()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        SyncState.foreground = hasFocus
    }

    private fun render() {
        val pairing = prefs.pairing
        val status = when {
            pairing == null -> R.string.status_unpaired
            !prefs.enabled -> R.string.status_off
            else -> SyncState.status
        }
        findViewById<TextView>(R.id.status).setText(status)
        findViewById<TextView>(R.id.server).text = pairing?.server.orEmpty()
        enabled.isEnabled = pairing != null
        enabled.isChecked = pairing != null && prefs.enabled
        findViewById<View>(R.id.battery).visibility = if (hasBatteryExemption()) View.GONE else View.VISIBLE
        findViewById<TextView>(R.id.folder_path).text = folderName()
        val showDevices = pairing != null && prefs.enabled
        findViewById<View>(R.id.devices_title).visibility = if (showDevices) View.VISIBLE else View.GONE
        findViewById<TextView>(R.id.devices).apply {
            visibility = if (showDevices) View.VISIBLE else View.GONE
            val devices = knownDevices(this@MainActivity)
            text = if (devices.isEmpty()) getString(R.string.devices_none)
            else devices.joinToString("\n") { describeDevice(this@MainActivity, it) }
        }
        findViewById<TextView>(R.id.auto).setText(
            when {
                !LogcatWatcher.isAllowed(this) -> R.string.auto_off
                SyncState.autoSend -> R.string.auto_on
                else -> R.string.auto_waiting
            }
        )
    }

    private fun renderUpdate() {
        val release = Updater.available(this)
        val idle = Updater.work == Updater.Work.NONE
        // 有新版本时显示在最上方，从通知进来就能看到。
        findViewById<Button>(R.id.install).apply {
            visibility = if (release != null) View.VISIBLE else View.GONE
            isEnabled = idle
            text = if (Updater.work == Updater.Work.DOWNLOADING) {
                getString(R.string.update_downloading, Updater.percent)
            } else {
                release?.let { getString(R.string.update_install, it.version) }
            }
        }
        findViewById<Button>(R.id.update).apply {
            isEnabled = idle
            setText(if (Updater.work == Updater.Work.CHECKING) R.string.update_checking else R.string.update_check)
        }
        // 下载期间离开了本界面时，等用户回来再打开安装界面。
        try {
            Updater.takeDownloaded(this)?.let(::startActivity)
        } catch (_: ActivityNotFoundException) {
            toast(R.string.toast_no_installer)
        }
    }

    private fun installUpdate() {
        val release = Updater.available(this) ?: return
        Updater.download(this, release) { toast(R.string.toast_update_failed) }
    }

    private fun checkForUpdate() {
        Updater.check(this, { toast(R.string.toast_check_failed) }) {
            if (it == null) toast(R.string.toast_latest) else toast(getString(R.string.update_found, it.version))
        }
    }

    private fun setEnabled(on: Boolean) {
        prefs.enabled = on
        if (on) SyncService.start(this) else SyncService.stop(this)
        render()
    }

    private fun sendClipboard() {
        val text = getSystemService(ClipboardManager::class.java).readText(skipSensitive = false)
        val problem = if (text == null) R.string.toast_empty else SyncService.submit(this, text, manual = true)
        if (problem != null) toast(problem)
    }

    private fun handleLink(intent: Intent) {
        if (intent.action == Intent.ACTION_VIEW) intent.dataString?.let(::confirmPairing)
    }

    /** 任何网页或应用都能打开 clipsync:// 链接，所以必须由用户确认，不能直接生效。 */
    private fun confirmPairing(text: String) {
        val pairing = Pairing.parse(text)
        if (pairing == null) {
            toast(R.string.toast_bad_link)
            return
        }
        AlertDialog.Builder(this)
            .setTitle(R.string.pair_title)
            .setMessage(getString(R.string.pair_message, pairing.server))
            .setNegativeButton(R.string.cancel, null)
            .setPositiveButton(R.string.pair) { _, _ ->
                SyncService.stop(this)
                prefs.pairing = pairing
                link.text.clear()
                setEnabled(true)
            }
            .show()
    }

    /** 用内置的扫描界面识别二维码，不依赖 Google 服务。 */
    @Suppress("DEPRECATION")
    private fun scan() {
        val intent = Intent(this, CaptureActivity::class.java)
            .setAction("com.google.zxing.client.android.SCAN")
            .putExtra("SCAN_FORMATS", "QR_CODE")
            .putExtra("PROMPT_MESSAGE", getString(R.string.scan_prompt))
            .putExtra("BEEP_ENABLED", false)
            .putExtra("SCAN_ORIENTATION_LOCKED", false)
        startActivityForResult(intent, REQUEST_SCAN)
    }

    private fun chooseFolder() {
        if (prefs.folder == null) return pickFolder()
        AlertDialog.Builder(this)
            .setTitle(R.string.folder_title)
            .setItems(arrayOf(getString(R.string.folder_pick), getString(R.string.folder_default))) { _, which ->
                if (which == 0) pickFolder() else setFolder(null)
            }
            .show()
    }

    @Suppress("DEPRECATION")
    private fun pickFolder() {
        try {
            startActivityForResult(Intent(Intent.ACTION_OPEN_DOCUMENT_TREE), REQUEST_FOLDER)
        } catch (_: ActivityNotFoundException) {
            toast(R.string.toast_no_picker)
        }
    }

    @Deprecated("Deprecated in Java")
    @Suppress("DEPRECATION")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (resultCode != RESULT_OK) return
        when (requestCode) {
            REQUEST_SCAN -> data?.getStringExtra("SCAN_RESULT")?.let(::confirmPairing)
            REQUEST_FOLDER -> data?.data?.let(::setFolder)
        }
    }

    private fun setFolder(folder: Uri?) {
        val access = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
        for (old in contentResolver.persistedUriPermissions) {
            if (old.uri != folder) contentResolver.releasePersistableUriPermission(old.uri, access)
        }
        // 重启手机后仍能写入这个文件夹。
        if (folder != null) contentResolver.takePersistableUriPermission(folder, access)
        prefs.folder = folder?.toString()
        render()
    }

    /** 文件夹的可读名称，例如“Documents/ClipSync”。 */
    private fun folderName(): String {
        val folder = prefs.folder
        if (folder != null) {
            val path = DocumentsContract.getTreeDocumentId(Uri.parse(folder))
            return path.substringAfter(':').ifEmpty { path }
        }
        val inDownloads = Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q
        return getString(if (inDownloads) R.string.folder_downloads else R.string.folder_app)
    }

    private fun hasBatteryExemption() =
        getSystemService(PowerManager::class.java).isIgnoringBatteryOptimizations(packageName)

    @SuppressLint("BatteryLife")
    private fun requestBatteryExemption() {
        startActivity(
            Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:$packageName"))
        )
    }

    private fun toast(message: Int) = toast(getString(message))

    private fun toast(message: String) = Toast.makeText(this, message, Toast.LENGTH_SHORT).show()

    private companion object {
        const val REQUEST_SCAN = 1
        const val REQUEST_FOLDER = 2
    }
}
