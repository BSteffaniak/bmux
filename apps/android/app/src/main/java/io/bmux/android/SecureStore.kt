package io.bmux.android

import android.content.Context
import android.content.SharedPreferences
import android.util.Log
import androidx.security.crypto.EncryptedSharedPreferences
import androidx.security.crypto.MasterKey
import org.json.JSONArray
import org.json.JSONObject
import java.security.KeyStore

/** When the app last reached, or failed to reach, a saved host. */
data class HostHealth(
    val host: String,
    val lastSuccessMs: Long?,
    val lastFailureMs: Long?,
)

/**
 * App preferences about saved hosts, in encrypted shared preferences. The saved hosts
 * themselves (alias, pinned host key, principal) and this device's key belong to the
 * Rust core, under [mobileStorageDir].
 *
 * What it keeps is only a convenience (host order, the last host), so a store that cannot be
 * read, such as one restored from another device without its Keystore key, starts afresh
 * instead of stopping the app; backups leave it out (res/xml/backup_rules.xml).
 */
class SecureStore(
    context: Context,
    storeName: String = "bmux_mobile_secure_store",
) {
    /** Null only when even a fresh store cannot be made: then nothing is remembered. */
    private val prefs: SharedPreferences? = open(context.applicationContext, storeName)

    fun saveLastConnectedHost(host: String) {
        prefs?.edit()?.putString(KEY_LAST_HOST, host)?.apply()
    }

    fun lastConnectedHost(): String? = read { it.getString(KEY_LAST_HOST, null) }

    fun recordHostHealth(host: String, success: Boolean, timestampMs: Long) {
        val map = loadHostHealth().associateBy { it.host }.toMutableMap()
        val existing = map[host]
        map[host] = HostHealth(
            host = host,
            lastSuccessMs = if (success) timestampMs else existing?.lastSuccessMs,
            lastFailureMs = if (success) existing?.lastFailureMs else timestampMs,
        )
        saveHostHealth(map.values)
    }

    fun loadHostHealth(): List<HostHealth> {
        val raw = read { it.getString(KEY_HEALTH, null) } ?: return emptyList()
        val array = runCatching { JSONArray(raw) }.getOrElse { return emptyList() }
        return buildList {
            for (index in 0 until array.length()) {
                val item = array.optJSONObject(index) ?: continue
                add(
                    HostHealth(
                        host = item.optString("host"),
                        lastSuccessMs = if (item.isNull("lastSuccessMs")) null else item.optLong("lastSuccessMs"),
                        lastFailureMs = if (item.isNull("lastFailureMs")) null else item.optLong("lastFailureMs"),
                    ),
                )
            }
        }
    }

    /** Drop what the app remembers about a host the core forgot. */
    fun forgetHost(host: String) {
        saveHostHealth(loadHostHealth().filter { it.host != host })
        if (lastConnectedHost() == host) {
            prefs?.edit()?.remove(KEY_LAST_HOST)?.apply()
        }
    }

    private fun saveHostHealth(entries: Collection<HostHealth>) {
        val array = JSONArray()
        entries.forEach {
            array.put(
                JSONObject()
                    .put("host", it.host)
                    .put("lastSuccessMs", it.lastSuccessMs ?: JSONObject.NULL)
                    .put("lastFailureMs", it.lastFailureMs ?: JSONObject.NULL),
            )
        }
        prefs?.edit()?.putString(KEY_HEALTH, array.toString())?.apply()
    }

    /** A value that cannot be decrypted reads as missing. */
    private fun <T> read(get: (SharedPreferences) -> T?): T? =
        prefs?.let { runCatching { get(it) }.getOrNull() }

    private companion object {
        const val KEY_LAST_HOST = "last_host"
        const val KEY_HEALTH = "host_health"
        const val TAG = "BmuxSecureStore"

        @Suppress("DEPRECATION")
        fun create(context: Context, name: String): SharedPreferences = EncryptedSharedPreferences.create(
            context,
            name,
            MasterKey.Builder(context)
                .setKeyScheme(MasterKey.KeyScheme.AES256_GCM)
                .build(),
            EncryptedSharedPreferences.PrefKeyEncryptionScheme.AES256_SIV,
            EncryptedSharedPreferences.PrefValueEncryptionScheme.AES256_GCM,
        )

        /**
         * The store [name], or a fresh one when it cannot be opened (its keyset was restored
         * without the Keystore key that encrypts it, or is damaged), or, when that fails too, a
         * fresh one under a fresh master key (the old one is unusable).
         */
        @Suppress("DEPRECATION")
        fun open(context: Context, name: String): SharedPreferences? =
            runCatching { create(context, name) }.recoverCatching { error ->
                Log.w(TAG, "encrypted preferences unreadable; starting them afresh", error)
                context.deleteSharedPreferences(name)
                create(context, name)
            }.recoverCatching { error ->
                Log.w(TAG, "encryption key unusable; replacing it", error)
                KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
                    .deleteEntry(MasterKey.DEFAULT_MASTER_KEY_ALIAS)
                context.deleteSharedPreferences(name)
                create(context, name)
            }.onFailure { Log.e(TAG, "encrypted preferences unavailable", it) }.getOrNull()
    }
}
