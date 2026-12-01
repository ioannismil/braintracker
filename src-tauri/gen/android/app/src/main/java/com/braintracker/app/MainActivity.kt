package com.braintracker.app

import android.content.ActivityNotFoundException
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.OpenableColumns
import android.webkit.MimeTypeMap
import android.widget.Toast
import androidx.activity.enableEdgeToEdge
import androidx.core.content.FileProvider
import org.json.JSONArray
import org.json.JSONObject
import java.io.File

class MainActivity : TauriActivity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    askForLocalNetwork()
    if (savedInstanceState == null) handle(intent)
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    handle(intent)
  }

  private fun handle(intent: Intent?) {
    when (intent?.action) {
      Intent.ACTION_SEND, Intent.ACTION_SEND_MULTIPLE -> keepShared(intent)
      Intent.ACTION_VIEW -> intent.data?.takeIf { it.scheme == "btopen" }?.let { openAttachment(it.schemeSpecificPart) }
    }
  }

  /**
   * Sync talks to the PC on the home network. From Android 17 (API 37) that needs the
   * "local network" permission (shown as Nearby devices); without it every connection to the
   * PC just times out. Asked for once; if it's refused, the app's sync error says where to allow it.
   */
  private fun askForLocalNetwork() {
    if (Build.VERSION.SDK_INT < 37) return
    val permission = "android.permission.ACCESS_LOCAL_NETWORK"
    if (checkSelfPermission(permission) != PackageManager.PERMISSION_GRANTED) {
      requestPermissions(arrayOf(permission), 4781)
    }
  }

  // ---------- shared to BrainTracker from another app ----------

  /**
   * Copies a share into the cache for the app to pick up (src-tauri/src/share.rs): its own
   * folder with the files as 0, 1, 2… and then share.json saying what they are, written last
   * so a half-copied share is never taken.
   */
  private fun keepShared(intent: Intent) {
    val uris = mutableListOf<Uri>()
    if (intent.action == Intent.ACTION_SEND) {
      streamExtra(intent)?.let { uris.add(it) }
    } else {
      streamListExtra(intent)?.let { uris.addAll(it) }
    }
    val text = intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString() ?: ""
    val subject = intent.getStringExtra(Intent.EXTRA_SUBJECT) ?: intent.getStringExtra(Intent.EXTRA_TITLE) ?: ""
    if (uris.isEmpty() && text.isBlank()) return

    val dir = File(cacheDir, "shared/${System.currentTimeMillis()}-${(Math.random() * 1_000_000).toInt()}")
    dir.mkdirs()
    val files = JSONArray()
    var tooBig = false
    uris.forEachIndexed { i, uri ->
      // Only content:// from other apps: a file:// path (or our own files) could point at this
      // app's private data.
      if (uri.scheme != "content" || uri.authority?.startsWith(packageName) == true) return@forEachIndexed
      try {
        if (copy(uri, File(dir, "$i"))) {
          files.put(
            JSONObject()
              .put("path", "$i")
              .put("name", displayName(uri) ?: "file")
              .put("type", contentResolver.getType(uri) ?: ""),
          )
        } else {
          tooBig = true
        }
      } catch (e: Exception) {
        // Unreadable: left out.
      }
    }
    if (tooBig) Toast.makeText(this, "Files over 50 MB can’t be added to a note.", Toast.LENGTH_LONG).show()
    val json = JSONObject().put("subject", subject).put("text", text).put("files", files)
    val part = File(dir, "share.json.part")
    part.writeText(json.toString())
    part.renameTo(File(dir, "share.json"))
  }

  @Suppress("DEPRECATION")
  private fun streamExtra(intent: Intent): Uri? =
    if (Build.VERSION.SDK_INT >= 33) intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
    else intent.getParcelableExtra(Intent.EXTRA_STREAM)

  @Suppress("DEPRECATION")
  private fun streamListExtra(intent: Intent): List<Uri>? =
    if (Build.VERSION.SDK_INT >= 33) intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
    else intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM)

  /** Copies a shared file; false (and nothing kept) if it's over the 50 MB attachment limit. */
  private fun copy(uri: Uri, to: File): Boolean {
    val max = 50L * 1024 * 1024
    contentResolver.openInputStream(uri)?.use { input ->
      to.outputStream().use { output ->
        val buf = ByteArray(64 * 1024)
        var total = 0L
        while (true) {
          val n = input.read(buf)
          if (n < 0) break
          total += n
          if (total > max) {
            output.close()
            to.delete()
            return false
          }
          output.write(buf, 0, n)
        }
      }
    } ?: return false
    return true
  }

  private fun displayName(uri: Uri): String? =
    contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
      if (c.moveToFirst()) c.getString(0) else null
    }

  // ---------- opening a note's attached file ----------

  /**
   * btopen:<file> (from open_attachment in lib.rs): shows a file from the app's images folder
   * in an app that can open it. It's copied into the cache under its own name first, and
   * shared through the FileProvider, readable only by the app that opens it.
   */
  private fun openAttachment(name: String) {
    if (!Regex("^[A-Za-z0-9._-]+$").matches(name) || name.contains("..")) return
    val src = File(applicationInfo.dataDir, "images/$name")
    if (!src.isFile) return
    val dir = File(cacheDir, "open")
    dir.deleteRecursively()
    dir.mkdirs()
    // "1733059200000-0-a1b2c3-report.pdf" is shown as "report.pdf".
    val shownName = name.split("-", limit = 4).getOrNull(3)?.takeIf { it.isNotEmpty() } ?: name
    val shown = File(dir, shownName)
    src.copyTo(shown, overwrite = true)
    val uri = FileProvider.getUriForFile(this, "$packageName.fileprovider", shown)
    val type = MimeTypeMap.getSingleton().getMimeTypeFromExtension(shown.extension.lowercase()) ?: "*/*"
    val view = Intent(Intent.ACTION_VIEW).setDataAndType(uri, type).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    try {
      startActivity(Intent.createChooser(view, shownName))
    } catch (e: ActivityNotFoundException) {
      Toast.makeText(this, "No app on this phone opens this kind of file.", Toast.LENGTH_LONG).show()
    }
  }
}
