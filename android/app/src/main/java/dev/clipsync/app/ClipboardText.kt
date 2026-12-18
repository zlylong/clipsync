package dev.clipsync.app

import android.content.ClipboardManager

private const val EXTRA_IS_SENSITIVE = "android.content.extra.IS_SENSITIVE"

/**
 * 读取剪贴板文本；没有文本或系统不允许读取时返回 null。
 * [skipSensitive] 为真时跳过被标记为敏感的内容（例如密码管理器复制的密码）。
 */
fun ClipboardManager.readText(skipSensitive: Boolean): String? {
    val clip = primaryClip ?: return null
    if (skipSensitive && clip.description?.extras?.getBoolean(EXTRA_IS_SENSITIVE) == true) return null
    if (clip.itemCount == 0) return null
    return clip.getItemAt(0).text?.toString()?.takeIf { it.isNotEmpty() }
}
