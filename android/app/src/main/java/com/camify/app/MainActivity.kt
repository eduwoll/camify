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
 * Quem controla a transmissão é a GUI desktop pelo AOA: ao conectar o
 * acessório, o Android abre esta Activity, que repassa o `UsbAccessory` ao
 * `StreamService`. O marcador `probe` no serial abre o controle persistente
 * (handshake de capacidades; a câmera só abre no primeiro `start`).
 */
class MainActivity : Activity() {
    companion object {
        private const val REQUEST_PERMISSIONS = 100
        private const val POLL_INTERVAL_MS = 500L
    }

    private lateinit var statusView: TextView
    private lateinit var errorView: TextView
    private lateinit var statsView: TextView
    private lateinit var warningView: TextView
    private lateinit var infoView: TextView

    private var cameras: List<CameraInfo> = emptyList()
    private var pendingAccessory = false
    private var permissionRequested = false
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
        buildUi()
        loadCameras()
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
        maybeStartAccessory()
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
            text = "Celular como webcam via USB (AOA)"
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
            showError("Nenhuma câmera compatível encontrada.")
        }
    }

    /** Câmera padrão: a frontal (webcam), senão a primeira. */
    private fun defaultCamera(): CameraInfo? =
        cameras.firstOrNull { it.facing == Facing.FRONT } ?: cameras.firstOrNull()

    /** Modo padrão: o primeiro H.264 (maior resolução), senão o primeiro disponível. */
    private fun defaultMode(camera: CameraInfo): Mode? =
        camera.modes.firstOrNull { it.codec == Codec.H264 } ?: camera.modes.firstOrNull()

    /**
     * Intent `USB_ACCESSORY_ATTACHED`: entrega o acessório ao `StreamService`.
     *
     * O serviço é quem abre o fd (o acessório é exclusivo e pode haver um
     * stream antigo para fechar antes). O serial do descritor carrega
     * `serial|camera|mode` ou, para o controle persistente, `...|||probe`.
     */
    private fun maybeStartAccessory() {
        val usb = getSystemService(USB_SERVICE) as? UsbManager ?: return
        val action = intent?.action
        val fromAttach = action == UsbManager.ACTION_USB_ACCESSORY_ATTACHED
        if (!fromAttach && usb.accessoryList.isNullOrEmpty()) return

        @Suppress("DEPRECATION")
        val extra = intent?.getParcelableExtra<UsbAccessory>(UsbManager.EXTRA_ACCESSORY)
        val accessory = extra ?: usb.accessoryList?.firstOrNull() ?: return

        pendingAccessory = false
        if (!usb.hasPermission(accessory)) {
            Log.e("Camify", "AOA: sem permissão para o acessório ${accessory.model}")
            showError("Permissão do acessório USB negada.")
            return
        }

        if (cameras.isEmpty()) loadCameras()

        // O host pode codificar a escolha no serial: "serial|camera|mode".
        val parts = (accessory.serial ?: "").split('|')
        val isControl = parts.getOrNull(3)?.trim()
            ?.equals(Probe.MODE_PROBE, ignoreCase = true) == true
        if (isControl) {
            Log.d("Camify", "AOA: controle persistente (handshake de capacidades)")
            if (startAccessoryService(accessory, control = true)) {
                // O serviço mantém o acessório aberto; a Activity não é mais
                // necessária nesta conexão.
                finishAndRemoveTask()
            }
            return
        }

        if (!hasPermission(Manifest.permission.CAMERA)) {
            pendingAccessory = true
            requestNeededPermissions()
            return
        }

        val requestedCamera = parts.getOrNull(1)?.takeIf { it.isNotBlank() }
        val requestedMode = parts.getOrNull(2)?.takeIf { it.isNotBlank() }
        val resolved = resolveRequestedMode(requestedMode)
        val camera = resolved?.first
            ?: requestedCamera?.let { id -> cameras.firstOrNull { it.id == id } }
            ?: defaultCamera()
        val mode = resolved?.second ?: camera?.let { defaultMode(it) }

        if (camera == null || mode == null) {
            showError("Nenhuma câmera/modo compatível para iniciar no AOA.")
            return
        }

        Log.d("Camify", "AOA: camera=${camera.id} mode=${mode.id} serial=${accessory.serial}")
        startAccessoryService(accessory, control = false, camera = camera, mode = mode)
    }

    /**
     * Inicia o serviço com o `UsbAccessory` (Parcelable, sem fd). O serviço
     * abre o acessório depois de fechar um stream anterior.
     */
    private fun startAccessoryService(
        accessory: UsbAccessory,
        control: Boolean,
        camera: CameraInfo? = null,
        mode: Mode? = null
    ): Boolean {
        val service = Intent(this, StreamService::class.java)
            .putExtra(StreamService.EXTRA_ACCESSORY, accessory)
        if (control) service.action = StreamService.ACTION_CONTROL
        camera?.let { service.putExtra(StreamService.EXTRA_CAMERA_ID, it.id) }
        mode?.let { service.putExtra(StreamService.EXTRA_MODE, it.id) }
        return try {
            // Controle e stream entram em foreground: o attach pode chegar
            // com o app em background e startService seria recusado.
            startForegroundService(service)
            true
        } catch (t: Throwable) {
            Log.e("Camify", "AOA: startService falhou: ${t.message}")
            showError("Falha ao iniciar o serviço AOA: ${t.message ?: t.javaClass.simpleName}")
            false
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
            showError("Permissão de câmera negada. O Camify não pode transmitir.")
            return
        }

        if (cameras.isEmpty()) loadCameras()
        if (pendingAccessory) maybeStartAccessory()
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

    // ------------------------------------------------------------------
    // Polling de Status
    // ------------------------------------------------------------------

    private fun refreshUi() {
        val running = Status.running

        statusView.text = when {
            running -> "Transmitindo"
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
