package dev.clipsync.app

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.app.AlertDialog
import android.content.ClipboardManager
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.provider.Settings
import android.view.View
import android.widget.Button
import android.widget.EditText
import android.widget.Switch
import android.widget.TextView
import android.widget.Toast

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
        findViewById<Button>(R.id.send).setOnClickListener { sendClipboard() }
        findViewById<Button>(R.id.battery).setOnClickListener { requestBatteryExemption() }

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 0)
        }
        // 旋转屏幕等重建时不再重复处理同一个链接。
        if (savedInstanceState == null) handleLink(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handleLink(intent)
    }

    override fun onResume() {
        super.onResume()
        SyncState.listener = ::render
        if (prefs.enabled && prefs.pairing != null) SyncService.start(this)
        render()
    }

    override fun onPause() {
        SyncState.listener = null
        super.onPause()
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
        findViewById<TextView>(R.id.auto)
            .setText(if (LogcatWatcher.isAllowed(this)) R.string.auto_on else R.string.auto_off)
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

    private fun hasBatteryExemption() =
        getSystemService(PowerManager::class.java).isIgnoringBatteryOptimizations(packageName)

    @SuppressLint("BatteryLife")
    private fun requestBatteryExemption() {
        startActivity(
            Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:$packageName"))
        )
    }

    private fun toast(message: Int) = Toast.makeText(this, message, Toast.LENGTH_SHORT).show()
}
