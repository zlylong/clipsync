package dev.clipsync.app

import android.content.Context

/** 保存在应用私有目录，且清单中已关闭备份。 */
class Prefs(context: Context) {
    private val store = context.applicationContext.getSharedPreferences("clipsync", Context.MODE_PRIVATE)

    var pairing: Pairing?
        get() {
            val server = store.getString("server", null) ?: return null
            val key = store.getString("key", null) ?: return null
            return Pairing(server, key)
        }
        set(value) {
            store.edit()
                .putString("server", value?.server)
                .putString("key", value?.key)
                .remove("lastTs")
                .apply()
        }

    var enabled: Boolean
        get() = store.getBoolean("enabled", false)
        set(value) = store.edit().putBoolean("enabled", value).apply()

    /** 最近一次发送或收到的内容的时间，用来判断补收的内容是否过时。 */
    var lastTs: Long
        get() = store.getLong("lastTs", 0)
        set(value) = store.edit().putLong("lastTs", value).apply()
}
