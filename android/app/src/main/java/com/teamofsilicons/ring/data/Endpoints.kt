package com.teamofsilicons.ring.data

import com.teamofsilicons.ring.BuildConfig
import okhttp3.HttpUrl.Companion.toHttpUrlOrNull

/**
 * Every teamofsilicons.com address the app uses. Nothing else in `android/` spells one out.
 *
 * `backend.ring.teamofsilicons.com` is Ring's server, which the app calls. The others are pages a
 * person opens; the server names them in `/v1/meta`, so a copy of Ring run by another company only
 * needs its server's address (Settings > About > Server), and these are for until it has answered.
 */
object Endpoints {
    const val RING_BACKEND = "https://backend.ring.teamofsilicons.com"
    const val RING_PAGES = "https://ring.teamofsilicons.com"
    const val ACCOUNTS_PAGES = "https://accounts.teamofsilicons.com"

    /** The server when none is saved. Debug builds use the developer's, from `build.gradle.kts`. */
    val defaultBackend: String = BuildConfig.DEV_BACKEND_URL.ifEmpty { RING_BACKEND }

    fun privacy(meta: Meta?) = page(meta, "privacy")

    private fun page(meta: Meta?, path: String) =
        (meta?.webUrl?.ifEmpty { null } ?: RING_PAGES).trimEnd('/') + "/" + path

    /**
     * Whether `text` may be this app's server. A session token is sent there, and release builds
     * forbid cleartext traffic, so only debug builds may point at http://.
     */
    fun isValidBackend(text: String): Boolean {
        val url = text.trim().toHttpUrlOrNull() ?: return false
        return url.isHttps || BuildConfig.DEBUG
    }
}
