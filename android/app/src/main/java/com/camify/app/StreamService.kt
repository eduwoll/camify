package com.camify.app

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.IBinder
import android.os.ParcelFileDescriptor
import android.util.Log
import java.util.concurrent.Executors

/**
 * Foreground service tipo "camera": mantém a captura e o socket ativos.
 * Aceita troca de modo em runtime sem reiniciar o processo.
 */
class StreamService : Service() {
    companion object {
        const val ACTION_START = "com.camify.app.action.START"
        const val ACTION_STOP = "com.camify.app.action.STOP"
        const val ACTION_SET_MODE = "com.camify.app.action.SET_MODE"
        const val ACTION_SET_CAMERA = "com.camify.app.action.SET_CAMERA"

        const val EXTRA_CAMERA_ID = "cameraId"
        const val EXTRA_MODE = "mode"
        /**
         * fd bruto do acessório AOA (int). FDs não podem ir no Intent de um
         * service; o fd é do mesmo processo, então o service o adota.
         */
        const val EXTRA_ACCESSORY_FD = "accessoryFd"

        private const val CHANNEL_ID = "camify"
        private const val NOTIFICATION_ID = 1

        /** Espera o Camera2 concluir o close antes de reabrir o device. */
        private const val MODE_SWITCH_SETTLE_MS = 300L
    }

    private var sender: FrameSender? = null
    private var source: VideoSource? = null
    private var cameraId: String = "0"
    private var stopping = false
    /** O stream atual usa o fd do acessório AOA (sem TCP/ServerSocket). */
    private var aoaTransport = false
    /** Câmeras enumeradas no início; o handshake anuncia todas à GUI. */
    private var cameras: List<CameraInfo> = emptyList()

    /** Serializa start/stop/troca de modo numa única thread de controle. */
    private val transitionLock = Any()
    private val control = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "camify-control").apply { isDaemon = true }
    }

    @Volatile private var destroyed = false

    /** Identifica o stream atual; erros de um stream antigo são ignorados. */
    private var generation = 0

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        createNotificationChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> submit { stopEverything() }

            ACTION_SET_MODE -> {
                val modeId = intent.getStringExtra(EXTRA_MODE)
                submit { setMode(modeId) }
            }

            ACTION_SET_CAMERA -> {
                val newCamera = intent.getStringExtra(EXTRA_CAMERA_ID)
                submit { setCamera(newCamera) }
            }

            else -> submit { startStreaming(intent) }
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        destroyed = true
        // Espera uma transição em andamento e garante a limpeza.
        synchronized(transitionLock) {
            // Se o serviço foi encerrado sem passar por `stopEverything`
            // (ex.: sistema matando o processo), avisa o host para ele não
            // ficar tentando reconectar um stream que não existe mais.
            if (!stopping) sender?.sendTextNow(Protocol.CMD_STOPPED)
            releaseStream()
            Status.running = false
            Status.modeId = ""
        }
        control.shutdownNow()
        super.onDestroy()
    }

    private fun submit(block: () -> Unit) {
        try {
            control.execute {
                if (destroyed) return@execute
                synchronized(transitionLock) {
                    if (destroyed) return@execute
                    block()
                }
            }
        } catch (_: Exception) {
            // Serviço já sendo encerrado.
        }
    }

    // ------------------------------------------------------------------
    // Início / troca de modo
    // ------------------------------------------------------------------

    private fun startStreaming(intent: Intent?) {
        val accessory = accessoryFrom(intent)
        if (sender != null) {
            if (accessory == null) return
            // Um novo anexo AOA substitui o stream atual (TCP ou AOA).
            generation++
            releaseStream()
            Status.running = false
            Status.clearError()
        }
        startStreaming(
            requestedCamera = intent?.getStringExtra(EXTRA_CAMERA_ID) ?: cameraId,
            requestedMode = intent?.getStringExtra(EXTRA_MODE),
            accessory = accessory
        )
    }

    private fun accessoryFrom(intent: Intent?): ParcelFileDescriptor? {
        val fd = intent?.getIntExtra(EXTRA_ACCESSORY_FD, -1) ?: -1
        if (fd < 0) return null
        intent?.removeExtra(EXTRA_ACCESSORY_FD)
        return try {
            ParcelFileDescriptor.fromFd(fd)
        } catch (t: Throwable) {
            Log.e("Camify", "fd do acessório inválido: ${t.message}")
            runCatching { ParcelFileDescriptor.adoptFd(fd).close() }
            null
        }
    }

    private fun startStreaming(
        requestedCamera: String,
        requestedMode: String?,
        accessory: ParcelFileDescriptor? = null
    ) {
        if (sender != null) return
        stopping = false

        // Precisa entrar em foreground rapidamente. Se o sistema recusar
        // (por exemplo, permissão de câmera revogada), encerra sem crash.
        if (!enterForeground("Iniciando câmera…")) return
        if (!checkCameraPermission()) return

        refreshCameras()
        val camera = resolveCamera(requestedCamera) ?: run {
            fail("Nenhuma câmera disponível")
            return
        }
        val mode = resolveMode(camera, requestedMode) ?: run {
            fail("Nenhum modo compatível com ${camera.label}")
            return
        }

        aoaTransport = accessory != null
        Status.reset()
        launchStream(camera, mode, accessory)
        updateNotification()
    }

    /**
     * Troca o modo com o serviço já rodando: derruba source + sender atuais
     * (fecha o ServerSocket, o host reconecta) e sobe o novo par.
     */
    private fun setMode(requested: String?) {
        if (requested.isNullOrBlank()) return
        if (aoaTransport) {
            Status.lastError =
                "Troca de modo não é suportada no transporte AOA; pare e inicie de novo."
            return
        }

        if (sender == null) {
            // Serviço parado: apenas inicia já no modo pedido.
            Log.d("Camify", "set_mode (parado) -> $requested")
            startStreaming(requestedCamera = cameraId, requestedMode = requested)
            return
        }

        val camera = resolveCamera(cameraId) ?: run {
            fail("Câmera indisponível para trocar de modo")
            return
        }
        val mode = resolveMode(camera, requested) ?: run {
            fail("Modo $requested indisponível em ${camera.label}")
            return
        }

        val previous = Status.modeId
        if (mode.id == previous) {
            Log.d("Camify", "set_mode ignorado (já ativo): ${mode.id}")
            return
        }

        Log.d("Camify", "set_mode $previous -> ${mode.id} (camera=${camera.id})")

        // Invalida callbacks do stream antigo antes de derrubá-lo.
        generation++
        releaseStream()

        // Camera2 fecha o device de forma assíncrona; evita CAMERA_IN_USE.
        try {
            Thread.sleep(MODE_SWITCH_SETTLE_MS)
        } catch (_: InterruptedException) {
            return
        }
        if (destroyed) return

        Status.clearError()
        launchStream(camera, mode)
        updateNotification()
        Log.d("Camify", "set_mode ok: ${Status.modeId}")
    }

    /**
     * Troca a câmera mantendo o FrameSender/socket. Em modos com encoder
     * (H.264/HEVC/MPEG-4) reaproveita o encoder (troca só a sessão Camera2);
     * em raw recria apenas o source.
     * Exige que a nova câmera suporte o modo ativo, para o host não precisar
     * renegociar codec/resolução.
     */
    private fun setCamera(requestedId: String?) {
        if (requestedId.isNullOrBlank()) return
        if (aoaTransport) {
            Status.lastError =
                "Troca de câmera não é suportada no transporte AOA; pare e inicie de novo."
            return
        }
        if (sender == null) {
            cameraId = requestedId
            return
        }

        val camera = resolveCamera(requestedId) ?: run {
            fail("Câmera $requestedId indisponível")
            return
        }
        if (camera.id == cameraId) return

        val modeId = Status.modeId
        val mode = camera.modes.firstOrNull { it.id == modeId }
        if (mode == null) {
            Status.lastError =
                "Modo ${modeId.ifBlank { "?" }} indisponível em ${camera.label}. " +
                    "Pare a transmissão para trocar."
            return
        }

        Log.d("Camify", "set_camera $cameraId -> ${camera.id} mode=$modeId")
        val current = source
        if (current is CameraStreamer) {
            // Mesmo encoder e mesmo socket; só a sessão Camera2 muda.
            current.switchCamera(camera.id)
        } else {
            runCatching { current?.stop() }
            source = null
            try {
                Thread.sleep(MODE_SWITCH_SETTLE_MS)
            } catch (_: InterruptedException) {
                return
            }
            if (destroyed) return
            val fs = sender ?: return
            val newSource = buildSource(camera, mode, fs, generation)
            source = newSource
            newSource.start()
        }

        cameraId = camera.id
        Status.cameraId = camera.id
        Status.cameraLabel = camera.label
        sender?.sendText("camera=${camera.id} facing=${camera.facing.wire}")
        updateNotification()
        Log.d("Camify", "set_camera ok: ${camera.id}")
    }

    /** Cria sender + source para o modo pedido e inicia a transmissão. */
    private fun launchStream(
        camera: CameraInfo,
        mode: Mode,
        accessory: ParcelFileDescriptor? = null
    ) {
        cameraId = camera.id
        Status.cameraId = camera.id
        Status.cameraLabel = camera.label
        Status.modeLabel = mode.label
        Status.modeId = mode.id
        Status.running = true

        val streamGeneration = ++generation

        val frameSender = FrameSender(
            cameraId = camera.id,
            facing = camera.facing.wire,
            mode = mode,
            modes = camera.modes,
            cameras = cameras.map { it.id to it.label },
            onKeyframeRequest = { source?.requestKeyframe() },
            onStopRequest = {
                // A GUI desktop pediu para parar: não devolve `stopped`.
                submit { stopEverything(notifyHost = false) }
            },
            onError = { message ->
                // Serializa a falha com stop/troca; erros antigos são ignorados.
                submit {
                    if (streamGeneration == generation) fail(message)
                }
            },
            accessory = accessory
        )
        sender = frameSender

        try {
            frameSender.start()
        } catch (t: Throwable) {
            fail("Falha ao iniciar o transporte: ${t.message ?: t.javaClass.simpleName}")
            return
        }

        val videoSource = buildSource(camera, mode, frameSender, streamGeneration)
        source = videoSource
        videoSource.start()

        Log.d("Camify", "stream_start mode=${mode.id} camera=${camera.id}")
    }

    /** Constrói o source do modo (sem iniciar): raw ou encoder de vídeo. */
    private fun buildSource(
        camera: CameraInfo,
        mode: Mode,
        frameSender: FrameSender,
        streamGeneration: Int
    ): VideoSource = if (mode.codec == Codec.RAW) {
        RawCapture(
            context = applicationContext,
            cameraId = camera.id,
            mode = mode,
            sender = frameSender,
            onError = { message ->
                submit {
                    if (streamGeneration == generation) fail(message)
                }
            }
        )
    } else {
        CameraStreamer(
            context = applicationContext,
            cameraId = camera.id,
            mode = mode,
            sender = frameSender,
            onError = { message ->
                submit {
                    if (streamGeneration == generation) fail(message)
                }
            }
        )
    }

    private fun enterForeground(text: String): Boolean = try {
        startForegroundCompat(text)
        true
    } catch (t: Throwable) {
        Status.lastError =
            "Falha ao iniciar serviço: ${t.message ?: t.javaClass.simpleName}"
        stopSelf()
        false
    }

    private fun checkCameraPermission(): Boolean {
        if (checkSelfPermission(Manifest.permission.CAMERA) ==
            PackageManager.PERMISSION_GRANTED
        ) {
            return true
        }
        fail("Permissão de câmera não concedida")
        return false
    }

    private fun refreshCameras() {
        cameras = try {
            Capabilities.enumerate(this)
        } catch (_: Throwable) {
            emptyList()
        }
    }

    private fun resolveCamera(id: String): CameraInfo? {
        if (cameras.isEmpty()) refreshCameras()
        return cameras.firstOrNull { it.id == id } ?: cameras.firstOrNull()
    }

    /**
     * Resolve o modo pedido pelo extra `mode`: id exato (`WxH@FPS:codec#tag`),
     * prefixo sem `#` (`WxH@FPS:codec`) ou label antigo.
     */
    private fun resolveMode(camera: CameraInfo, requested: String?): Mode? {
        if (requested.isNullOrBlank()) return camera.modes.firstOrNull()

        camera.modes.firstOrNull { it.id == requested }?.let { return it }
        // `--mode 1920x1080@30:hevc` escolhe a primeira variante (hardware).
        camera.modes.firstOrNull { it.id.startsWith("$requested#") }?.let { return it }

        // Compatibilidade: label antigo "WxH@FPS", sempre H.264.
        camera.modes.firstOrNull {
            it.codec == Codec.H264 && it.legacyLabel == requested
        }?.let { return it }
        return camera.modes.firstOrNull { it.label == requested }
            ?: camera.modes.firstOrNull()
    }

    private fun fail(message: String) {
        Log.e("Camify", "falha no stream: $message")
        Status.lastError = message
        stopEverything()
    }

    /** Para source e sender atuais, mantendo o serviço em foreground. */
    private fun releaseStream() {
        val currentSource = source
        source = null
        runCatching { currentSource?.stop() }

        val currentSender = sender
        sender = null
        runCatching { currentSender?.stop() }
        aoaTransport = false

        Status.clientConnected = false
        Status.fps = 0
        Status.kbps = 0
        Status.latencyMs = -1
    }

    private fun stopEverything(notifyHost: Boolean = true) {
        if (stopping) return
        stopping = true
        generation++
        Status.running = false
        Status.modeId = ""
        Status.cameraId = ""

        // Avisa o daemon que o app parou, para a GUI refletir o mesmo estado.
        if (notifyHost) sender?.sendTextNow(Protocol.CMD_STOPPED)

        releaseStream()

        try {
            stopForeground(STOP_FOREGROUND_REMOVE)
        } catch (_: Throwable) {
            // Serviço pode já estar saindo.
        }
        stopSelf()
    }

    // ------------------------------------------------------------------
    // Notificação
    // ------------------------------------------------------------------

    private fun createNotificationChannel() {
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        val channel = NotificationChannel(
            CHANNEL_ID,
            "Camify",
            NotificationManager.IMPORTANCE_LOW
        ).apply {
            description = "Transmissão da câmera"
            setShowBadge(false)
        }
        manager.createNotificationChannel(channel)
    }

    private fun startForegroundCompat(text: String) {
        val notification = buildNotification(text)
        startForeground(
            NOTIFICATION_ID,
            notification,
            ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA
        )
    }

    private fun updateNotification() {
        val text = "${Status.cameraLabel} · ${Status.modeLabel}"
        try {
            val manager =
                getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            manager.notify(NOTIFICATION_ID, buildNotification(text))
        } catch (_: Exception) {
            // Notificação é acessória.
        }
    }

    private fun buildNotification(text: String): Notification {
        val openIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP
        }
        val openPending = PendingIntent.getActivity(
            this,
            0,
            openIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        val stopIntent = Intent(this, StreamService::class.java).setAction(ACTION_STOP)
        val stopPending = PendingIntent.getService(
            this,
            1,
            stopIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        return Notification.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.presence_video_online)
            .setContentTitle("Camify")
            .setContentText(text)
            .setOngoing(true)
            .setContentIntent(openPending)
            .addAction(
                android.R.drawable.ic_menu_close_clear_cancel,
                "Parar",
                stopPending
            )
            .build()
    }
}
