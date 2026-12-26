package dev.clipsync.app

import android.content.Context
import android.os.Build
import android.provider.Settings
import android.text.format.DateUtils

/** 用户在系统设置中给手机起的名称；取不到时用型号。 */
fun deviceName(context: Context): String =
    Settings.Global.getString(context.contentResolver, Settings.Global.DEVICE_NAME)?.trim()?.takeIf { it.isNotEmpty() }
        ?: Build.MODEL

/** 其他设备。同步服务还没连上中转时（例如刚被系统重新启动），使用上次保存的列表。 */
fun knownDevices(context: Context): List<Device> =
    SyncState.devices.ifEmpty { Devices.sorted(Prefs(context).devices) }

/** 例如“办公室电脑 · Windows · 在线”。 */
fun describeDevice(context: Context, device: Device): String {
    val state = if (device.online) {
        context.getString(R.string.device_online)
    } else {
        val ago = DateUtils.getRelativeTimeSpanString(device.seen, System.currentTimeMillis(), DateUtils.MINUTE_IN_MILLIS)
        context.getString(R.string.device_seen, ago)
    }
    val system = when (device.os) {
        "windows" -> "Windows"
        "linux" -> "Linux"
        "android" -> "Android"
        else -> null
    }
    return listOfNotNull(device.name, system, state).joinToString(" · ")
}
