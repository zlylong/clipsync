package dev.clipsync.app

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/** 开机或应用更新后恢复同步。 */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action != Intent.ACTION_BOOT_COMPLETED && intent.action != Intent.ACTION_MY_PACKAGE_REPLACED) return
        if (intent.action == Intent.ACTION_MY_PACKAGE_REPLACED) Updater.cleanUp(context)
        val prefs = Prefs(context)
        if (prefs.enabled && prefs.pairing != null) SyncService.start(context)
    }
}
