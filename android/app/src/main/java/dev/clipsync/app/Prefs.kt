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
                .remove("received")
                .apply()
        }

    var enabled: Boolean
        get() = store.getBoolean("enabled", false)
        set(value) = store.edit().putBoolean("enabled", value).apply()

    /** 最近一次发送或收到的内容的时间，用来判断补收的内容是否过时。 */
    var lastTs: Long
        get() = store.getLong("lastTs", 0)
        set(value) = store.edit().putLong("lastTs", value).apply()

    /** 本机的随机标识，用来忽略自己发出的文件。 */
    val deviceId: String
        get() = store.getString("deviceId", null)
            ?: Keys.encode(Keys.random(16)).also { store.edit().putString("deviceId", it).apply() }

    /** 用户选择的存放文件夹（系统文件夹选择界面返回的地址）；为空时使用默认位置。 */
    var folder: String?
        get() = store.getString("folder", null)
        set(value) = store.edit().putString("folder", value).apply()

    /** 最近收到的文件的 ID，重连时不重复下载。 */
    fun hasReceived(id: String): Boolean = id in received()

    fun addReceived(id: String) {
        store.edit().putString("received", (received() + id).takeLast(200).joinToString(",")).apply()
    }

    private fun received(): List<String> = store.getString("received", null)?.split(',').orEmpty()
}
