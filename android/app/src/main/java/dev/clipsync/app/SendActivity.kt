package dev.clipsync.app

import android.app.Activity
import android.content.ClipboardManager
import android.content.Intent
import android.os.Bundle
import android.widget.Toast

/**
 * 没有可见界面的发送入口：处理分享、文字选择菜单，以及通知和磁贴。
 * 后两者需要读取剪贴板，必须等窗口获得焦点后系统才允许。
 */
class SendActivity : Activity() {
    private var handled = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        when (intent.action) {
            Intent.ACTION_SEND -> finishWith(intent.getCharSequenceExtra(Intent.EXTRA_TEXT), manual = true)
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
    }
}
