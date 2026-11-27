package com.camify.app

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.Typeface
import android.hardware.usb.UsbAccessory
import android.hardware.usb.UsbManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import android.util.Log
import android.view.View
import android.view.WindowManager
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import java.util.Locale

/**
 * Painel somente leitura: status, câmera/modo ativos e estatísticas.
 *
 * Quem controla a transmissão é a GUI desktop. Ela inicia o app com
 * `adb shell am start` usando os extras `autostart`, `mode` e, opcionalmente,
 * `camera`; o mesmo caminho é usado para trocar o modo em runtime
 * (ACTION_SET_MODE). Não existem botões de iniciar/parar aqui.
 *
 * O extra `probePort` pede só as capacidades (câmeras/modos): a Activity
 * envia o handshake de probe ao PC e fecha a conexão, sem abrir a câmera.
 */
class MainActivity : Activity() {
    companion object {
        private const val REQUEST_PERMISSIONS = 100
        private const val POLL_INTERVAL_MS = 500L
        private const val START_TIMEOUT_MS = 5000L
    }

    private lateinit var statusView: TextView
    private lateinit var errorView: TextView
    private lateinit var statsView: TextView
    private lateinit var warningView: TextView
    private lateinit var infoView: TextView

    private var cameras: List<CameraInfo> = emptyList()
    private var pendingAutostart = false
    private var pendingAccessory = false
    private var permissionRequested = false
    private var startRequestedAt = 0L
    private var uiError: String? = null

    private val handler = Handler(Looper.getMainLooper())
    private val refreshTask = object : Runnable {
        override fun run() {
            refreshUi()
            handler.postDelayed(this, POLL_INTERVAL_MS)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        pendingAutostart = intent?.getBooleanExtra("autostart", false) == true
        // Consome o extra para uma recriação da Activity não iniciar sozinha.
        intent?.removeExtra("autostart")

        buildUi()
        loadCameras()
        maybeSendProbe()
        maybeStartAccessory()
        requestNeededPermissions()
    }

    override fun onResume() {
        super.onResume()
        handler.removeCallbacks(refreshTask)
        handler.post(refreshTask)
    }

    override fun onPause() {
        handler.removeCallbacks(refreshTask)
        super.onPause()
    }

    override fun onDestroy() {
        handler.removeCallbacksAndMessages(null)
        super.onDestroy()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        pendingAutostart = intent.getBooleanExtra("autostart", false)
        Log.d("Camify", "onNewIntent autostart=$pendingAutostart mode=${intent.getStringExtra("mode")}")
        intent.removeExtra("autostart")
        maybeSendProbe()
        maybeStartAccessory()
        if (pendingAutostart && hasPermission(Manifest.permission.CAMERA)) {
            maybeAutostart()
        }
        maybeSwitchCamera()
    }

    // ------------------------------------------------------------------
    // UI
    // ------------------------------------------------------------------

    private fun buildUi() {
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(24), dp(20), dp(24))
        }

        root.addView(TextView(this).apply {
            text = "Camify"
            textSize = 28f
            setTypeface(typeface, Typeface.BOLD)
        })
        root.addView(TextView(this).apply {
            text = "Celular como webcam via ADB"
            textSize = 14f
            alpha = 0.7f
        })

        statusView = TextView(this).apply {
            text = "Aguardando o PC"
            textSize = 18f
            setTypeface(typeface, Typeface.BOLD)
            setPadding(0, dp(20), 0, 0)
        }
        root.addView(statusView)

        errorView = TextView(this).apply {
            textSize = 14f
            setTextColor(Color.parseColor("#EF5350"))
            setPadding(0, dp(6), 0, 0)
            visibility = View.GONE
        }
        root.addView(errorView)

        warningView = TextView(this).apply {
            textSize = 13f
            setTextColor(Color.parseColor("#FFB74D"))
            setPadding(0, dp(6), 0, 0)
            visibility = View.GONE
        }
        root.addView(
            warningView,
            LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            )
        )

        statsView = TextView(this).apply {
            textSize = 14f
            typeface = Typeface.MONOSPACE
            text = "aguardando início"
            setPadding(0, dp(20), 0, 0)
        }
        root.addView(statsView)

        infoView = TextView(this).apply {
            textSize = 13f
            alpha = 0.75f
            setPadding(0, dp(20), 0, 0)
            text = "Aguardando a GUI do Camify no PC iniciar a transmissão."
        }
        root.addView(infoView)

        val scroll = ScrollView(this).apply {
            isFillViewport = true
            addView(root)
        }
        setContentView(scroll)
    }

    private fun dp(value: Int): Int =
        (value * resources.displayMetrics.density).toInt()

    // ------------------------------------------------------------------
    // Câmeras e modos
    // ------------------------------------------------------------------

    private fun loadCameras() {
        uiError = null
        cameras = try {
            Capabilities.enumerate(this)
        } catch (_: Throwable) {
            emptyList()
        }
        if (cameras.isEmpty()) {
            startRequestedAt = 0L
            showError("Nenhuma câmera compatível encontrada.")
        }
    }

    /** Câmera padrão: extra `camera`, depois a frontal (webcam), depois a primeira. */
    private fun defaultCamera(): CameraInfo? {
        val requested = intent?.getStringExtra("camera")
        return cameras.firstOrNull { it.id == requested }
            ?: cameras.firstOrNull { it.facing == Facing.FRONT }
            ?: cameras.firstOrNull()
    }

    /** Modo padrão: o primeiro H.264 (maior resolução), senão o primeiro disponível. */
    private fun defaultMode(camera: CameraInfo): Mode? =
        camera.modes.firstOrNull { it.codec == Codec.H264 } ?: camera.modes.firstOrNull()

    /**
     * Extra `probePort`: devolve as capacidades ao PC sem iniciar o stream.
     *
     * O `camifyd --probe` já deixou o `adb reverse` e o listener prontos
     * antes do `am start`, então basta conectar e enviar o handshake.
     */
    private fun maybeSendProbe() {
        val port = intent?.getIntExtra(Probe.EXTRA_PORT, 0) ?: 0
        if (port <= 0) return
        intent?.removeExtra(Probe.EXTRA_PORT)
        if (cameras.isEmpty()) loadCameras()
        Log.d("Camify", "probe solicitado (porta $port)")
        Probe.sendAsync(this, port, cameras, defaultCamera())
    }

    /**
     * Intent `USB_ACCESSORY_ATTACHED`: inicia o stream pelo fd do acessório.
     *
     * O serial do descritor pode carregar `serial|camera|mode`, o que permite
     * ao host escolher câmera/modo no AOA sem depender do adb.
     */
    private fun maybeStartAccessory() {
        val usb = getSystemService(USB_SERVICE) as? UsbManager ?: return
        val action = intent?.action
        val fromAttach = action == UsbManager.ACTION_USB_ACCESSORY_ATTACHED
        if (!fromAttach && usb.accessoryList.isNullOrEmpty()) return

        @Suppress("DEPRECATION")
        val extra = intent?.getParcelableExtra<UsbAccessory>(UsbManager.EXTRA_ACCESSORY)
        val accessory = extra ?: usb.accessoryList?.firstOrNull() ?: return

        if (!hasPermission(Manifest.permission.CAMERA)) {
            pendingAccessory = true
            requestNeededPermissions()
            return
        }
        pendingAccessory = false

        if (!usb.hasPermission(accessory)) {
            Log.e("Camify", "AOA: sem permissão para o acessório ${accessory.model}")
            showError("Permissão do acessório USB negada.")
            return
        }

        val pfd = try {
            usb.openAccessory(accessory)
        } catch (t: Throwable) {
            Log.e("Camify", "AOA: openAccessory falhou: ${t.message}")
            null
        }
        if (pfd == null) {
            showError("Não foi possível abrir o acessório USB.")
            return
        }

        if (cameras.isEmpty()) loadCameras()

        // O host pode codificar a escolha no serial: "serial|camera|mode".
        val parts = (accessory.serial ?: "").split('|')
        val requestedCamera = parts.getOrNull(1)?.takeIf { it.isNotBlank() }
        val requestedMode = parts.getOrNull(2)?.takeIf { it.isNotBlank() }
        val resolved = resolveRequestedMode(requestedMode)
        val camera = resolved?.first
            ?: requestedCamera?.let { id -> cameras.firstOrNull { it.id == id } }
            ?: defaultCamera()
        val mode = resolved?.second ?: camera?.let { defaultMode(it) }

        if (camera == null || mode == null) {
            runCatching { pfd.close() }
            showError("Nenhuma câmera/modo compatível para iniciar no AOA.")
            return
        }

        Log.d("Camify", "AOA: camera=${camera.id} mode=${mode.id} serial=${accessory.serial}")
        // FDs não podem ser gravados no Intent de um service; como o fd é do
        // mesmo processo, passamos o número e o service o adota via fromFd.
        val fd = pfd.detachFd()
        val service = Intent(this, StreamService::class.java)
            .putExtra(StreamService.EXTRA_CAMERA_ID, camera.id)
            .putExtra(StreamService.EXTRA_MODE, mode.id)
            .putExtra(StreamService.EXTRA_ACCESSORY_FD, fd)
        try {
            startForegroundService(service)
        } catch (t: Throwable) {
            Log.e("Camify", "AOA: startForegroundService falhou: ${t.message}")
            showError("Falha ao iniciar o serviço AOA: ${t.message ?: t.javaClass.simpleName}")
            runCatching { ParcelFileDescriptor.adoptFd(fd).close() }
        }
    }

    // ------------------------------------------------------------------
    // Permissões
    // ------------------------------------------------------------------

    private fun hasPermission(permission: String): Boolean =
        checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED

    private fun requestNeededPermissions() {
        val needed = ArrayList<String>()
        val needsCamera = !hasPermission(Manifest.permission.CAMERA)
        if (needsCamera) needed.add(Manifest.permission.CAMERA)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            !hasPermission(Manifest.permission.POST_NOTIFICATIONS)
        ) {
            needed.add(Manifest.permission.POST_NOTIFICATIONS)
        }

        if (needed.isNotEmpty() && !permissionRequested) {
            permissionRequested = true
            requestPermissions(needed.toTypedArray(), REQUEST_PERMISSIONS)
        }

        // Notificação não bloqueia o autostart.
        if (!needsCamera) {
            maybeAutostart()
            maybeSwitchCamera()
        }
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode != REQUEST_PERMISSIONS) return
        permissionRequested = false

        if (!hasPermission(Manifest.permission.CAMERA)) {
            pendingAutostart = false
            showError("Permissão de câmera negada. O Camify não pode transmitir.")
            return
        }

        if (cameras.isEmpty()) loadCameras()
        maybeAutostart()
        maybeSwitchCamera()
        if (pendingAccessory) maybeStartAccessory()
    }

    /** Extra opcional `camera=<id>` para trocar de câmera em runtime. */
    private fun maybeSwitchCamera() {
        val id = intent?.getStringExtra("camera") ?: return
        intent?.removeExtra("camera")
        if (cameras.isEmpty()) return
        val camera = cameras.firstOrNull { it.id == id } ?: return

        if (!Status.running) return
        if (camera.id == Status.cameraId) return
        Log.d("Camify", "switch_camera (extra) -> ${camera.id}")
        startService(
            Intent(this, StreamService::class.java)
                .setAction(StreamService.ACTION_SET_CAMERA)
                .putExtra(StreamService.EXTRA_CAMERA_ID, camera.id)
        )
    }

    /**
     * `autostart=true` é o único caminho para iniciar o stream, enviado pela
     * GUI desktop. Se o serviço já estiver rodando e um `mode` for pedido,
     * troca o modo em runtime (derruba o socket e o daemon reconecta).
     */
    private fun maybeAutostart() {
        if (!pendingAutostart) return
        if (!hasPermission(Manifest.permission.CAMERA)) return
        pendingAutostart = false

        val requested = intent?.getStringExtra("mode")
        val resolved = resolveRequestedMode(requested)
        Log.d(
            "Camify",
            "maybeAutostart requested=$requested resolved=${resolved?.second?.id} " +
                "running=${Status.running} active=${Status.modeId}"
        )

        if (Status.running) {
            if (requested.isNullOrBlank()) {
                // Troca só de câmera, mantendo o modo atual.
                val requestedCamera = intent?.getStringExtra("camera")
                if (!requestedCamera.isNullOrBlank() &&
                    requestedCamera != Status.cameraId
                ) {
                    startService(
                        Intent(this@MainActivity, StreamService::class.java)
                            .setAction(StreamService.ACTION_SET_CAMERA)
                            .putExtra(StreamService.EXTRA_CAMERA_ID, requestedCamera)
                    )
                }
                return
            }
            val targetId = resolved?.second?.id ?: requested
            if (Status.modeId == targetId) {
                Log.d("Camify", "autostart: modo já ativo $targetId")
                return
            }
            Log.d("Camify", "autostart: trocando ${Status.modeId} -> $targetId")
            val setModeIntent = Intent(this@MainActivity, StreamService::class.java)
                .setAction(StreamService.ACTION_SET_MODE)
                .putExtra(StreamService.EXTRA_MODE, targetId)
            try {
                startService(setModeIntent)
            } catch (t: Throwable) {
                showError(
                    "Falha ao trocar de modo: ${t.message ?: t.javaClass.simpleName}"
                )
            }
            return
        }

        val camera = resolved?.first ?: defaultCamera()
        val mode = resolved?.second ?: camera?.let { defaultMode(it) }
        if (camera == null || mode == null) {
            showError("Nenhuma câmera/modo compatível para iniciar.")
            return
        }
        startStream(camera, mode)
    }

    /** Resolve o extra `mode` em (câmera, modo): id novo ou label antigo. */
    private fun resolveRequestedMode(requested: String?): Pair<CameraInfo, Mode>? {
        if (requested.isNullOrBlank()) return null

        // Câmera padrão primeiro; depois frontal e as demais.
        val preferred = defaultCamera()
        val ordered = cameras.sortedBy { c ->
            when {
                c.id == preferred?.id -> 0
                c.facing == Facing.FRONT -> 1
                else -> 2
            }
        }
        for (camera in ordered) {
            camera.modes.firstOrNull { it.id == requested }
                ?.let { return camera to it }
            camera.modes.firstOrNull { it.id.startsWith("$requested#") }
                ?.let { return camera to it }
        }
        // Compatibilidade: label antigo "WxH@FPS", sempre H.264.
        for (camera in cameras) {
            camera.modes.firstOrNull {
                it.codec == Codec.H264 && it.legacyLabel == requested
            }?.let { return camera to it }
        }
        for (camera in cameras) {
            camera.modes.firstOrNull { it.label == requested }
                ?.let { return camera to it }
        }
        return null
    }

    // ------------------------------------------------------------------
    // Controle do serviço
    // ------------------------------------------------------------------

    private fun startStream(camera: CameraInfo, mode: Mode) {
        if (Status.running) return
        if (!hasPermission(Manifest.permission.CAMERA)) {
            requestNeededPermissions()
            return
        }

        Status.clearError()
        uiError = null
        errorView.visibility = View.GONE
        startRequestedAt = SystemClock.elapsedRealtime()

        val intent = Intent(this@MainActivity, StreamService::class.java)
            .putExtra(StreamService.EXTRA_CAMERA_ID, camera.id)
            .putExtra(StreamService.EXTRA_MODE, mode.id)
        try {
            startForegroundService(intent)
        } catch (t: Throwable) {
            startRequestedAt = 0L
            showError("Falha ao iniciar o serviço: ${t.message ?: t.javaClass.simpleName}")
        }
    }

    // ------------------------------------------------------------------
    // Polling de Status
    // ------------------------------------------------------------------

    private fun refreshUi() {
        val running = Status.running
        if (running) startRequestedAt = 0L

        val starting = !running &&
            startRequestedAt > 0L &&
            SystemClock.elapsedRealtime() - startRequestedAt < START_TIMEOUT_MS &&
            Status.lastError == null

        statusView.text = when {
            running -> "Transmitindo"
            starting -> "Iniciando…"
            else -> "Aguardando o PC"
        }
        statusView.setTextColor(
            if (running) Color.parseColor("#66BB6A") else Color.LTGRAY
        )

        val error = Status.lastError ?: uiError
        if (!error.isNullOrBlank()) {
            errorView.text = error
            errorView.visibility = View.VISIBLE
        } else {
            errorView.visibility = View.GONE
        }

        statsView.text = if (running) {
            buildString {
                append("câmera: ").append(Status.cameraLabel.ifEmpty { "—" })
                append("\nmodo: ").append(Status.modeLabel.ifEmpty { "—" })
                append("\n\nfps: ").append(Status.fps)
                append("   bitrate: ")
                append(String.format(Locale.US, "%.2f", Status.kbps / 1000.0))
                append(" Mbps\n")
                append("frames: ").append(Status.framesSent)
                append("   descartados: ").append(Status.framesDropped).append('\n')
                append("bytes: ").append(formatBytes(Status.bytesSent)).append('\n')
                append("latência (fila): ")
                append(if (Status.latencyMs < 0) "—" else "${Status.latencyMs} ms")
                append('\n')
                append("cliente: ")
                append(if (Status.clientConnected) "conectado" else "aguardando")
            }
        } else {
            "aguardando início"
        }

        infoView.text = if (running) {
            "A transmissão é controlada pela GUI do Camify no PC."
        } else {
            "Aguardando a GUI do Camify no PC iniciar a transmissão."
        }

        updateRawWarning()
    }

    /** Aviso de banda para o modo raw ativo acima do link estimado. */
    private fun updateRawWarning() {
        val modeId = Status.modeId
        val mode = if (modeId.isNotEmpty()) {
            cameras.asSequence()
                .flatMap { it.modes.asSequence() }
                .firstOrNull { it.id == modeId }
        } else {
            null
        }
        val available = Status.linkBytesPerSec
        if (mode != null && mode.codec == Codec.RAW &&
            mode.bandwidthBytesPerSec > available
        ) {
            val mb = { value: Long ->
                String.format(Locale.US, "%.1f", value / 1_000_000.0)
            }
            warningView.text =
                "⚠ ${mode.legacyLabel} raw prevê ${mb(mode.bandwidthBytesPerSec)} MB/s; " +
                    "a banda estimada é ~${mb(available)} MB/s. Frames podem ser perdidos."
            warningView.visibility = View.VISIBLE
        } else {
            warningView.visibility = View.GONE
        }
    }

    private fun showError(message: String) {
        uiError = message
        errorView.text = message
        errorView.visibility = View.VISIBLE
    }

    private fun formatBytes(bytes: Long): String = when {
        bytes >= 1_073_741_824L ->
            String.format(Locale.US, "%.2f GB", bytes / 1_073_741_824.0)
        bytes >= 1_048_576L ->
            String.format(Locale.US, "%.1f MB", bytes / 1_048_576.0)
        bytes >= 1_024L ->
            String.format(Locale.US, "%.1f KB", bytes / 1_024.0)
        else -> "$bytes B"
    }
}
