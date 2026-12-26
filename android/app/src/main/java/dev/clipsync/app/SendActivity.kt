package dev.clipsync.app

import android.app.Activity
import android.content.ClipboardManager
import android.widget.Toast

/**
 * 没有可见界面：由通知、磁贴和自动发送打开，读取剪贴板并发送。必须等窗口获得焦点后系统才允许读取。
 * 只有本应用能打开它（清单中没有对外开放），否则其他应用可以让它把剪贴板发出去。
 * 其他应用的分享由 [ShareActivity] 处理。
 */
class SendActivity : Activity() {
    private var handled = false

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus || handled) return
        handled = true
        val auto = intent.getBooleanExtra(EXTRA_AUTO, false)
        val text = getSystemService(ClipboardManager::class.java).readText(skipSensitive = auto)
        val problem =
            if (text.isNullOrEmpty()) R.string.toast_empty
            else SyncService.submit(this, text, manual = !auto)
        if (problem != null && !auto) Toast.makeText(this, problem, Toast.LENGTH_SHORT).show()
        finish()
    }

    companion object {
        const val EXTRA_AUTO = "auto"
    }
}
