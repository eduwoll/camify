package com.camify.app

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.Typeface
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.view.View
import android.view.WindowManager
import android.widget.AdapterView
import android.widget.ArrayAdapter
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Spinner
import android.widget.TextView
import java.util.Locale

/**
 * UI mínima (Views programáticas) para selecionar câmera/modo e controlar
 * o serviço de transmissão.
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
    private lateinit var cameraSpinner: Spinner
    private lateinit var codecSpinner: Spinner
    private lateinit var modeSpinner: Spinner
    private lateinit var startButton: Button
    private lateinit var stopButton: Button

    private var cameras: List<CameraInfo> = emptyList()
    /** Codecs disponíveis na câmera selecionada (dropdown "Compressão"). */
    private var codecs: List<Codec> = emptyList()
    private var codecsCameraId: String? = null
    /** Modos do codec selecionado (dropdown "Modo"). */
    private var modes: List<Mode> = emptyList()
    private var modesCameraId: String? = null
    private var modesCodec: Codec? = null
    private var pendingAutostart = false
    private var permissionRequested = false
    private var syncingCamera = false
    private var syncingCodec = false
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
            text = "Parado"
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

        root.addView(sectionLabel("Câmera"))
        cameraSpinner = Spinner(this)
        root.addView(
            cameraSpinner,
            LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            )
        )

        root.addView(sectionLabel("Compressão"))
        codecSpinner = Spinner(this)
        root.addView(
            codecSpinner,
            LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            )
        )

        root.addView(sectionLabel("Modo"))
        modeSpinner = Spinner(this)
        root.addView(
            modeSpinner,
            LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            )
        )

        warningView = TextView(this).apply {
            textSize = 13f
            setTextColor(Color.parseColor("#FFB74D"))
            setPadding(0, dp(4), 0, 0)
            visibility = View.GONE
        }
        root.addView(
            warningView,
            LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            )
        )

        val buttons = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, dp(16), 0, 0)
        }
        startButton = Button(this).apply {
            text = "Iniciar"
            setOnClickListener { startStream() }
        }
        stopButton = Button(this).apply {
            text = "Parar"
            isEnabled = false
            setOnClickListener { stopStream() }
        }
        buttons.addView(
            startButton,
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
                .apply { marginEnd = dp(8) }
        )
        buttons.addView(
            stopButton,
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
                .apply { marginStart = dp(8) }
        )
        root.addView(buttons)

        statsView = TextView(this).apply {
            textSize = 14f
            typeface = Typeface.MONOSPACE
            text = "aguardando início"
            setPadding(0, dp(20), 0, 0)
        }
        root.addView(statsView)

        root.addView(TextView(this).apply {
            textSize = 13f
            alpha = 0.75f
            setPadding(0, dp(20), 0, 0)
            text = "No PC:\n" +
                "  adb forward tcp:5000 tcp:5000\n" +
                "  camify-cli --host 127.0.0.1:5000\n\n" +
                "Mantenha a tela ligada durante a transmissão."
        })

        val scroll = ScrollView(this).apply {
            isFillViewport = true
            addView(root)
        }
        setContentView(scroll)
    }

    private fun sectionLabel(text: String): TextView = TextView(this).apply {
        this.text = text
        textSize = 13f
        alpha = 0.8f
        setPadding(0, dp(16), 0, dp(4))
    }

    private fun dp(value: Int): Int =
        (value * resources.displayMetrics.density).toInt()

    // ------------------------------------------------------------------
    // Câmeras e modos
    // ------------------------------------------------------------------

    private fun loadCameras() {
        uiError = null
        modesCameraId = null
        modesCodec = null
        codecsCameraId = null
        cameras = try {
            Capabilities.enumerate(this)
        } catch (_: Throwable) {
            emptyList()
        }

        val labels = if (cameras.isEmpty()) {
            listOf("Nenhuma câmera")
        } else {
            cameras.map { it.label }
        }
        cameraSpinner.adapter = spinnerAdapter(labels)

        // Webcam: prefira a câmera frontal quando existir.
        val defaultIndex = cameras.indexOfFirst { it.facing == Facing.FRONT }
            .let { if (it >= 0) it else 0 }
        cameraSpinner.setSelection(defaultIndex)

        cameraSpinner.onItemSelectedListener =
            object : AdapterView.OnItemSelectedListener {
                override fun onItemSelected(
                    parent: AdapterView<*>?,
                    view: View?,
                    position: Int,
                    id: Long
                ) {
                    if (syncingCamera) return
                    val camera = cameras.getOrNull(position) ?: return
                    if (!Status.running) {
                        showCameraSelection(camera, preferredModeId = null)
                        return
                    }
                    if (camera.id != Status.cameraId) {
                        Log.d("Camify", "switch_camera (UI) -> ${camera.id}")
                        startService(
                            Intent(this@MainActivity, StreamService::class.java)
                                .setAction(StreamService.ACTION_SET_CAMERA)
                                .putExtra(StreamService.EXTRA_CAMERA_ID, camera.id)
                        )
                    }
                    showCameraSelection(
                        camera,
                        Status.modeId.takeIf { it.isNotEmpty() }
                    )
                }

                override fun onNothingSelected(parent: AdapterView<*>?) {}
            }

        codecSpinner.onItemSelectedListener =
            object : AdapterView.OnItemSelectedListener {
                override fun onItemSelected(
                    parent: AdapterView<*>?,
                    view: View?,
                    position: Int,
                    id: Long
                ) {
                    if (syncingCodec) return
                    val codec = codecs.getOrNull(position) ?: return
                    populateModes(cameraSpinner.selectedItemPosition, codec, null)
                }

                override fun onNothingSelected(parent: AdapterView<*>?) {}
            }

        modeSpinner.onItemSelectedListener =
            object : AdapterView.OnItemSelectedListener {
                override fun onItemSelected(
                    parent: AdapterView<*>?,
                    view: View?,
                    position: Int,
                    id: Long
                ) {
                    updateRawWarning()
                }

                override fun onNothingSelected(parent: AdapterView<*>?) {}
            }

        if (cameras.isEmpty()) {
            codecs = emptyList()
            modes = emptyList()
            codecSpinner.adapter = spinnerAdapter(listOf("—"))
            modeSpinner.adapter = spinnerAdapter(listOf("—"))
            startButton.isEnabled = false
            showError("Nenhuma câmera compatível encontrada.")
        } else {
            showCameraSelection(cameras[defaultIndex], preferredModeId = null)
        }
    }

    private fun spinnerAdapter(items: List<String>): ArrayAdapter<String> =
        ArrayAdapter(
            this,
            android.R.layout.simple_spinner_item,
            items
        ).apply {
            setDropDownViewResource(android.R.layout.simple_spinner_dropdown_item)
        }

    private fun selectedCodec(): Codec? =
        codecs.getOrNull(codecSpinner.selectedItemPosition)

    /** Câmera escolhida: lista seus codecs (H.264 primeiro) e os modos do codec ativo. */
    private fun showCameraSelection(camera: CameraInfo, preferredModeId: String?) {
        val preferredCodec = preferredModeId?.let { id ->
            camera.modes.firstOrNull { it.id == id }?.codec
        }
        val codec = populateCodecs(camera, preferredCodec)
        val cameraIndex = cameras.indexOfFirst { it.id == camera.id }
        populateModes(cameraIndex, codec, preferredModeId)
    }

    /** Preenche a dropdown de compressão e devolve o codec selecionado. */
    private fun populateCodecs(camera: CameraInfo, preferred: Codec?): Codec? {
        val available = camera.modes.map { it.codec }.distinct()
        if (codecs != available || codecsCameraId != camera.id) {
            codecs = available
            codecsCameraId = camera.id
            codecSpinner.adapter = spinnerAdapter(
                if (available.isEmpty()) listOf("—") else available.map { it.display }
            )
        }
        if (available.isEmpty()) return null

        // H.264 quando existir; senão mantém a escolha atual ou o primeiro.
        val current = available.getOrNull(codecSpinner.selectedItemPosition)
        val target = preferred?.takeIf { it in available }
            ?: if (Codec.H264 in available) Codec.H264 else (current ?: available.first())
        val index = available.indexOf(target)
        if (index >= 0 && index != codecSpinner.selectedItemPosition) {
            syncingCodec = true
            codecSpinner.setSelection(index)
            syncingCodec = false
        }
        return target
    }

    private fun populateModes(cameraIndex: Int, codec: Codec?, preferredModeId: String?) {
        val camera = cameras.getOrNull(cameraIndex) ?: return
        val selected = codec ?: selectedCodec() ?: return

        if (modesCameraId != camera.id || modesCodec != selected) {
            modes = camera.modes.filter { it.codec == selected }
            modesCameraId = camera.id
            modesCodec = selected
            modeSpinner.adapter = spinnerAdapter(
                if (modes.isEmpty()) listOf("Sem modos") else modes.map { it.label }
            )
        }

        if (preferredModeId != null) {
            val index = modes.indexOfFirst { it.id == preferredModeId }
            if (index >= 0 && index != modeSpinner.selectedItemPosition) {
                modeSpinner.setSelection(index)
            }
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
    }

    /** Extra opcional `camera=<id>` para trocar de câmera (também usado em testes). */
    private fun maybeSwitchCamera() {
        val id = intent?.getStringExtra("camera") ?: return
        intent?.removeExtra("camera")
        if (cameras.isEmpty()) return
        val camera = cameras.firstOrNull { it.id == id } ?: return

        val idx = cameras.indexOf(camera)
        if (idx >= 0) {
            if (idx != cameraSpinner.selectedItemPosition) {
                syncingCamera = true
                cameraSpinner.setSelection(idx)
                syncingCamera = false
            }
            showCameraSelection(
                camera,
                Status.modeId.takeIf { it.isNotEmpty() }
            )
        }

        if (!Status.running) return
        if (camera.id == Status.cameraId) return
        Log.d("Camify", "switch_camera (extra) -> ${camera.id}")
        startService(
            Intent(this, StreamService::class.java)
                .setAction(StreamService.ACTION_SET_CAMERA)
                .putExtra(StreamService.EXTRA_CAMERA_ID, camera.id)
        )
    }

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

        // Serviço já rodando: troca o modo em runtime (derruba o socket atual).
        if (Status.running) {
            val targetId = resolved?.second?.id ?: requested
            if (targetId.isNullOrBlank()) return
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

        // Parado: seleciona o modo pedido no spinner e inicia.
        if (resolved != null) {
            selectCameraAndMode(resolved.first, resolved.second)
            startStream(resolved.first, resolved.second)
        } else {
            startStream()
        }
    }

    /** Resolve o extra `mode` em (câmera, modo): id novo ou label antigo. */
    private fun resolveRequestedMode(requested: String?): Pair<CameraInfo, Mode>? {
        if (requested.isNullOrBlank()) return null

        // Prefira a câmera já selecionada; depois a frontal (webcam).
        val selectedId = cameras.getOrNull(cameraSpinner.selectedItemPosition)?.id
        val ordered = cameras.sortedBy { c ->
            when {
                c.id == selectedId -> 0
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

    private fun selectCameraAndMode(camera: CameraInfo, mode: Mode) {
        val cameraIndex = cameras.indexOfFirst { it.id == camera.id }
        if (cameraIndex < 0) return

        if (cameraSpinner.selectedItemPosition != cameraIndex) {
            syncingCamera = true
            cameraSpinner.setSelection(cameraIndex)
            syncingCamera = false
        }
        populateCodecs(camera, mode.codec)
        populateModes(cameraIndex, mode.codec, mode.id)
    }

    // ------------------------------------------------------------------
    // Controle do serviço
    // ------------------------------------------------------------------

    private fun startStream() {
        if (Status.running) return
        if (!hasPermission(Manifest.permission.CAMERA)) {
            requestNeededPermissions()
            return
        }
        if (cameras.isEmpty()) {
            showError("Nenhuma câmera disponível.")
            return
        }

        val camera = cameras.getOrNull(cameraSpinner.selectedItemPosition)
        if (camera == null) {
            showError("Selecione uma câmera.")
            return
        }
        val mode = modes.getOrNull(modeSpinner.selectedItemPosition)
            ?: modes.firstOrNull()
        if (mode == null) {
            showError("Nenhum modo compatível com ${camera.label}.")
            return
        }
        startStream(camera, mode)
    }

    /** Início com câmera/modo explícitos (autostart), sem depender do spinner. */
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

    private fun stopStream() {
        startRequestedAt = 0L
        val intent = Intent(this@MainActivity, StreamService::class.java)
            .setAction(StreamService.ACTION_STOP)
        try {
            startService(intent)
        } catch (_: Throwable) {
            stopService(Intent(this@MainActivity, StreamService::class.java))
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
            running -> "Transmitindo · ${Status.cameraLabel} · ${Status.modeLabel}"
            starting -> "Iniciando…"
            else -> "Parado"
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
                append("fps: ").append(Status.fps)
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

        startButton.isEnabled = !running && cameras.isNotEmpty()
        stopButton.isEnabled = running
        cameraSpinner.isEnabled = cameras.isNotEmpty()
        codecSpinner.isEnabled = !running && codecs.isNotEmpty()
        modeSpinner.isEnabled = !running && modes.isNotEmpty()
        updateRawWarning()

        // Mantém câmera/codec/modo sincronizados com o stream ativo, sem
        // iniciar nada: câmera continua habilitada, codec/modo não.
        if (running && Status.cameraId.isNotEmpty()) {
            val cameraIndex = cameras.indexOfFirst { it.id == Status.cameraId }
            val camera = cameras.getOrNull(cameraIndex)
            if (camera != null) {
                if (cameraIndex != cameraSpinner.selectedItemPosition) {
                    syncingCamera = true
                    cameraSpinner.setSelection(cameraIndex)
                    syncingCamera = false
                }
                showCameraSelection(
                    camera,
                    Status.modeId.takeIf { it.isNotEmpty() }
                )
            }
        }
    }

    /** Aviso de banda para modos raw acima do link estimado. */
    private fun updateRawWarning() {
        val mode = if (Status.running && Status.modeId.isNotEmpty()) {
            modes.firstOrNull { it.id == Status.modeId }
        } else {
            modes.getOrNull(modeSpinner.selectedItemPosition)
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
