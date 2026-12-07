package org.yuris.kernel

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.DocumentsContract
import android.provider.OpenableColumns
import android.util.Log
import androidx.core.content.ContextCompat
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.security.MessageDigest

/**
 * SAF/真实路径解析(配置页与库页共用)。
 *
 * <p>内核按真实文件路径读写,content:// URI 用不了;这里把目录/文件选择器
 * 的 tree/document URI 还原成绝对路径。判据与旧 SetupActivity 完全一致,
 * 只是从 1600 行 Java 壳里抽出来,Compose 配置页直接复用。
 */
object StoragePaths {
    private const val TAG = "yu-android"

    /** 导入字体的体积上限(防止误选超大文件把内存/私有目录打满)。 */
    private const val MAX_FONT_BYTES = 64L * 1024 * 1024

    data class PathResult(val path: String?, val error: String?)

    /** 当前是否已拿到内核读写真实路径所需的存储权限。 */
    fun hasStorageAccess(context: Context): Boolean {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            return Environment.isExternalStorageManager()
        }
        return ContextCompat.checkSelfPermission(
            context,
            Manifest.permission.READ_EXTERNAL_STORAGE,
        ) == PackageManager.PERMISSION_GRANTED
    }

    /**
     * 选中的目录 → 游戏根。
     *
     * <p>选目录不是门槛:能还原真实路径就接受,自动向上/向下一层定位
     * 只是便利;认不出来就把用户选中的目录交内核判。
     */
    fun resolveGameRoot(context: Context, uri: Uri): PathResult {
        var picked = realPathOf(context, uri)?.let(::File)
        if (picked == null) {
            return PathResult(null, t("无法解析该目录的路径,请换用「手动输入路径…」"))
        }
        if (!picked.isDirectory) {
            picked = picked.parentFile
        }
        if (picked == null) {
            return PathResult(null, t("无法解析该目录的路径,请换用「手动输入路径…」"))
        }
        val root = findGameRoot(picked)
            ?: singleChildGameRoot(picked)?.absolutePath
            ?: picked.absolutePath
        return PathResult(root, null)
    }

    /** 选中的目录 → 存档目录(传文件时取父目录)。 */
    fun resolveDirectory(context: Context, uri: Uri): PathResult {
        val path = realPathOf(context, uri)
            ?: return PathResult(null, t("无法解析该目录的路径"))
        var picked = File(path)
        if (!picked.isDirectory) {
            picked = picked.parentFile ?: return PathResult(null, t("无法解析该目录的路径"))
        }
        return PathResult(picked.absolutePath, null)
    }

    /** 选中的文件 → 真实路径(导入翻译等内核按路径读的普通文件)。 */
    fun resolveFile(context: Context, uri: Uri): PathResult {
        val path = realPathOf(context, uri)
            ?: return PathResult(
                null,
                t("无法解析该位置的路径,请从「内部存储 / 下载」里选"),
            )
        return PathResult(path, null)
    }

    /**
     * 选中的字体 → app 私有副本(内核只读这个副本)。
     *
     * <p>SAF 的 `content://` URI 只对当前进程有临时授权;裸路径在 Android 11+
     * 还取决于「所有文件访问」,且 OEM 文件管理器(vivo 等)的 `_data`/docId
     * 常常解析不到内核可读的真实路径。导入时立刻把字节复制进
     * `filesDir/fonts/`,内核拿到的永远是应用自己沙盒里的稳定文件,与
     * ROM/Android 版本/授权状态无关。
     */
    fun importFont(context: Context, uri: Uri): PathResult {
        val dir = File(context.filesDir, "fonts")
        if (!dir.isDirectory && !dir.mkdirs()) {
            return PathResult(null, t("无法创建字体目录"))
        }
        val display = displayNameOf(context, uri) ?: "font"
        val base = display
            .substringBeforeLast('.', display)
            .let { name ->
                // 只替换文件系统非法字符;中文/日文字体名原样保留,
                // 「导入字体」行的显示名与以前一致。
                buildString {
                    for (ch in name) {
                        append(
                            if (ch.isISOControl() || ch in "/\\:*?\"<>|") '_' else ch,
                        )
                    }
                }
            }
            .trim()
            .trim('.', ' ')
            .take(60)
            .ifEmpty { "font" }

        val digest = MessageDigest.getInstance("SHA-256")
        var head = ByteArray(0)
        var total = 0L
        val tmp = File.createTempFile("import-", ".tmp", dir)
        val startedAt = System.currentTimeMillis()
        val mime = try {
            context.contentResolver.getType(uri)
        } catch (_: Exception) {
            null
        }
        Log.i(
            TAG,
            "font-import: start uri=$uri mime=$mime display=$display" +
                " sizeHint=${queryLong(context, uri, OpenableColumns.SIZE)}" +
                " dir=${dir.absolutePath} existing=${dir.list()?.size ?: 0}",
        )
        try {
            val input = context.contentResolver.openInputStream(uri)
            if (input == null) {
                Log.w(TAG, "font-import: rejected, openInputStream returned null uri=$uri")
                return PathResult(null, t("无法打开所选字体文件"))
            }
            input.use { stream ->
                FileOutputStream(tmp).use { out ->
                    val buf = ByteArray(64 * 1024)
                    while (true) {
                        val n = stream.read(buf)
                        if (n < 0) {
                            break
                        }
                        if (total + n > MAX_FONT_BYTES) {
                            Log.w(TAG, "font-import: rejected, too large (> $MAX_FONT_BYTES) uri=$uri")
                            return PathResult(null, t("字体文件过大(超过 64 MB)"))
                        }
                        if (head.size < 4) {
                            head += buf.copyOfRange(0, minOf(n, 4 - head.size))
                        }
                        total += n
                        digest.update(buf, 0, n)
                        out.write(buf, 0, n)
                    }
                }
            }
            if (total == 0L) {
                Log.w(TAG, "font-import: rejected, empty file uri=$uri")
                return PathResult(null, t("所选字体文件为空"))
            }
            val ext = fontExtension(head)
            if (ext == null) {
                Log.w(
                    TAG,
                    "font-import: rejected, not sfnt/ttc head=${hex(head)} bytes=$total uri=$uri",
                )
                return PathResult(null, t("所选文件不是字体(支持 ttf/otf/ttc)"))
            }
            val sha = digest.digest().joinToString("") { "%02x".format(it) }
            val short = sha.take(8)
            Log.i(
                TAG,
                "font-import: copied bytes=$total head=${hex(head)} ext=$ext" +
                    " sha=${sha.take(16)} elapsedMs=${System.currentTimeMillis() - startedAt}",
            )
            // 同名同内容直接复用(重复导入/换游戏复用同一字体不产生新文件);
            // 同名不同内容才加哈希后缀,显示名尽量保持原文件名。
            var dst = File(dir, "$base$ext")
            var reused = sameFont(dst, total, sha)
            if (!reused) {
                if (dst.exists()) {
                    Log.i(TAG, "font-import: name collision with different content: ${dst.name}")
                    dst = File(dir, "$base-$short$ext")
                }
                reused = sameFont(dst, total, sha)
                if (!reused) {
                    if (dst.exists()) {
                        dst.delete()
                    }
                    if (!tmp.renameTo(dst)) {
                        Log.w(TAG, "font-import: rename failed, copying instead -> ${dst.absolutePath}")
                        tmp.copyTo(dst, overwrite = true)
                    }
                }
            }
            Log.i(
                TAG,
                "font-import: success path=${dst.absolutePath} size=${dst.length()}" +
                    " reused=$reused readable=${dst.canRead()}",
            )
            return PathResult(dst.absolutePath, null)
        } catch (error: Throwable) {
            Log.w(TAG, "font-import: exception uri=$uri", error)
            return PathResult(
                null,
                t("字体导入失败:%s", error.message ?: t("未知错误")),
            )
        } finally {
            tmp.delete()
        }
    }

    /** 字体文件头 → 规范扩展名;不是 sfnt/TTC 返回 null。 */
    private fun fontExtension(head: ByteArray): String? {
        if (head.size < 4) {
            return null
        }
        val tag = String(head, Charsets.ISO_8859_1)
        return when {
            head[0] == 0.toByte() && head[1] == 1.toByte() &&
                head[2] == 0.toByte() && head[3] == 0.toByte() -> ".ttf"
            tag == "true" || tag == "typ1" -> ".ttf"
            tag == "OTTO" -> ".otf"
            tag == "ttcf" -> ".ttc"
            else -> null
        }
    }

    /** 已有副本与传入字节同内容(长度 + 全量 SHA-256)。 */
    private fun sameFont(file: File, size: Long, sha: String): Boolean =
        file.isFile && file.length() == size && sha256Of(file) == sha

    private fun sha256Of(file: File): String? = try {
        val md = MessageDigest.getInstance("SHA-256")
        file.inputStream().use { input ->
            val buf = ByteArray(64 * 1024)
            while (true) {
                val n = input.read(buf)
                if (n < 0) {
                    break
                }
                md.update(buf, 0, n)
            }
        }
        md.digest().joinToString("") { "%02x".format(it) }
    } catch (_: Exception) {
        null
    }

    /** 选择器里的原始文件名(仅用于生成可读的副本文件名)。 */
    private fun displayNameOf(context: Context, uri: Uri): String? =
        try {
            context.contentResolver
                .query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
                ?.use { cursor ->
                    if (cursor.moveToFirst()) cursor.getString(0) else null
                }
        } catch (_: Exception) {
            null
        }

    /** 选择器列的 Long 值(字体大小提示;没有/provider 不支持时为 null)。 */
    private fun queryLong(context: Context, uri: Uri, column: String): Long? =
        try {
            context.contentResolver.query(uri, arrayOf(column), null, null, null)?.use { cursor ->
                if (cursor.moveToFirst() && !cursor.isNull(0)) cursor.getLong(0) else null
            }
        } catch (_: Exception) {
            null
        }

    private fun hex(bytes: ByteArray): String =
        bytes.joinToString("") { "%02x".format(it) }

    /** 从选中位置向上找能当数据入口的目录;找不到回 null。 */
    fun findGameRoot(start: File): String? {
        var cursor: File? = start
        for (depth in 0 until 4) {
            if (cursor == null) {
                break
            }
            val root = probeGameRoot(cursor)
            if (root != null) {
                return root
            }
            cursor = cursor.parentFile
        }
        return null
    }

    /** 直接子目录里只有**一个**能当数据入口时返回它;0 个或多个都回 null。 */
    fun singleChildGameRoot(dir: File): File? {
        val children = dir.listFiles() ?: return null
        var found: File? = null
        for (child in children) {
            if (child.isDirectory && probeGameRoot(child) != null) {
                if (found != null) {
                    return null
                }
                found = child
            }
        }
        return found
    }

    /** 内核判据(`Project::discover` 同一份代码);不是入口回 null。 */
    /** 内核 probe 的完整 JSON(ok/root/kind/packs/version/supported)。 */
    fun probeInfo(dir: File?): JSONObject? {
        if (dir == null) {
            return null
        }
        val reply = try {
            NativeHost.nativeProbeGameRoot(dir.absolutePath)
        } catch (error: Throwable) {
            Log.w(TAG, "nativeProbeGameRoot failed", error)
            return null
        }
        return try {
            val json = JSONObject(reply ?: "")
            if (json.optBoolean("ok", false)) json else null
        } catch (error: Exception) {
            Log.w(TAG, "nativeProbeGameRoot reply is not JSON: $reply", error)
            null
        }
    }

    fun probeGameRoot(dir: File?): String? {
        if (dir == null) {
            return null
        }
        val json = probeInfo(dir) ?: return null
        return json.optString("root", "").ifEmpty { dir.absolutePath }
    }

    /** document / tree URI → 真实路径(文件或目录)。 */
    fun realPathOf(context: Context, uri: Uri): String? {
        if ("file" == uri.scheme) {
            return uri.path
        }
        queryDataPath(context, uri)?.let { return it }
        val docId = try {
            documentIdOf(uri)
        } catch (_: Exception) {
            return null
        } ?: return null
        if (isTreeUri(uri)) {
            try {
                val document = DocumentsContract.buildDocumentUriUsingTree(uri, docId)
                queryDataPath(context, document)?.let { return it }
            } catch (_: Exception) {
                // provider 不支持 document 形态,继续按 docId 拼。
            }
        }
        if (docId.startsWith("raw:")) {
            return docId.substring(4)
        }
        if ("downloads" == docId) {
            return Environment.getExternalStoragePublicDirectory(
                Environment.DIRECTORY_DOWNLOADS,
            ).absolutePath
        }
        val colon = docId.indexOf(':')
        if (colon < 0) {
            return null
        }
        val volume = docId.substring(0, colon)
        var relative = docId.substring(colon + 1)
        if (relative.startsWith("raw:")) {
            return relative.substring(4)
        }
        if ("home" == volume) {
            return null
        }
        val base = if ("primary" == volume) {
            Environment.getExternalStorageDirectory()
        } else {
            File("/storage", volume)
        }
        if (relative.isEmpty()) {
            return if (base.isDirectory) base.absolutePath else null
        }
        if ("primary" != volume && volume.length < 2) {
            return null
        }
        val resolved = File(base, relative)
        return if (resolved.exists()) resolved.absolutePath else null
    }

    private fun documentIdOf(uri: Uri): String? {
        val segments = uri.pathSegments
        val tree = segments.size >= 2 && "tree" == segments[0]
        return if (tree) {
            DocumentsContract.getTreeDocumentId(uri)
        } else {
            DocumentsContract.getDocumentId(uri)
        }
    }

    private fun isTreeUri(uri: Uri): Boolean {
        val segments = uri.pathSegments
        return segments.size >= 2 && "tree" == segments[0]
    }

    private fun queryDataPath(context: Context, uri: Uri): String? {
        return try {
            context.contentResolver.query(uri, arrayOf("_data"), null, null, null)?.use { cursor ->
                if (cursor.moveToFirst()) {
                    cursor.getString(0)?.takeIf { it.isNotEmpty() }
                } else {
                    null
                }
            }
        } catch (_: Exception) {
            null
        }
    }
}
