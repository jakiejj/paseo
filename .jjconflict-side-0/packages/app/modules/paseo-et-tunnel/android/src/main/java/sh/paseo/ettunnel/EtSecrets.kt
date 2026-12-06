package sh.paseo.ettunnel

import android.content.Context
import android.content.SharedPreferences
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * SSH private keys and daemon tokens. Values are sealed with an AES-256-GCM key that
 * never leaves the AndroidKeyStore and stored base64 in private SharedPreferences.
 */
internal class EtSecrets(context: Context) {
  private val prefs: SharedPreferences =
    context.applicationContext.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

  companion object {
    private const val PREFS = "sh.paseo.et.secrets"
    private const val ALIAS = "sh.paseo.et.secrets.v1"
    private const val TRANSFORMATION = "AES/GCM/NoPadding"
    private const val IV_BYTES = 12
    private const val TAG_BITS = 128
  }

  @Synchronized
  fun get(key: String): String? {
    val stored = prefs.getString(key, null) ?: return null
    return guard("read") {
      val sealed = Base64.decode(stored, Base64.NO_WRAP)
      if (sealed.size <= IV_BYTES) throw IllegalStateException("Stored secret is truncated")
      val cipher = Cipher.getInstance(TRANSFORMATION)
      cipher.init(Cipher.DECRYPT_MODE, secretKey(), GCMParameterSpec(TAG_BITS, sealed, 0, IV_BYTES))
      String(cipher.doFinal(sealed, IV_BYTES, sealed.size - IV_BYTES), Charsets.UTF_8)
    }
  }

  @Synchronized
  fun set(key: String, value: String) {
    guard("write") {
      val cipher = Cipher.getInstance(TRANSFORMATION)
      cipher.init(Cipher.ENCRYPT_MODE, secretKey())
      val iv = cipher.iv
      val sealed = iv + cipher.doFinal(value.toByteArray(Charsets.UTF_8))
      if (!prefs.edit().putString(key, Base64.encodeToString(sealed, Base64.NO_WRAP)).commit()) {
        throw IllegalStateException("SharedPreferences commit failed")
      }
    }
  }

  @Synchronized
  fun delete(key: String) {
    guard("delete") {
      if (!prefs.edit().remove(key).commit()) throw IllegalStateException("SharedPreferences commit failed")
    }
  }

  private fun secretKey(): SecretKey {
    val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
    (store.getKey(ALIAS, null) as? SecretKey)?.let { return it }
    val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
    generator.init(
      KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
        .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
        .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
        .setKeySize(256)
        .build()
    )
    return generator.generateKey()
  }

  private inline fun <T> guard(action: String, body: () -> T): T = try {
    body()
  } catch (error: EtException) {
    throw error
  } catch (error: Exception) {
    throw EtException("ERR_SECRET", "Secret $action failed: ${error.message}", error)
  }
}
