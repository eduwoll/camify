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
import android.hardware.usb.UsbAccessory
import android.hardware.usb.UsbManager
import android.os.IBinder
import android.os.ParcelFileDescriptor
import android.util.Log
import java.io.BufferedReader
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.InputStreamReader
import java.util.concurrent.Executors
import kotlin.concurrent.thread

/**
 * Foreground service tipo "camera": mantém a captura e o socket ativos.
 * Aceita troca de modo em runtime sem reiniciar o processo.
 */
class StreamService : Service() {
    companion object {
        const val ACTION_START = "com.camify.app.action.START"
        const val ACTION_STOP = "com.camify.app.action.STOP"
        /** Probe de capacidades: abre o acessório, envia e encerra o serviço. */
        const val ACTION_CONTROL = "com.camify.app.action.CONTROL"

        const val EXTRA_CAMERA_ID = "cameraId"
        const val EXTRA_MODE = "mode"
        /** `UsbAccessory` (Parcelable) recebido no attach; o serviço abre o fd. */
        const val EXTRA_ACCESSORY = "accessory"

        private const val CHANNEL_ID = "camify"
        private const val NOTIFICATION_ID = 1
    }

    private var sender: FrameSender? = null
    private var source: VideoSource? = null
    private var cameraId: String = "0"
    private var stopping = false
    /** Câmeras enumeradas no início; o handshake anuncia todas à GUI. */
    private var cameras: List<CameraInfo> = emptyList()
    /** Link AOA persistente: fd original do acessório (não fechado no stop). */
    private var accessoryPfd: ParcelFileDescriptor? = null
    /** Dup usado só pela leitura de comandos enquanto o stream está parado. */
    private var controlReaderPfd: ParcelFileDescriptor? = null
    private var controlThread: Thread? = null
    @Volatile private var controlReading = false
    /** true quando o host mantém o acessório aberto e manda start/stop. */
    @Volatile private var persistent = false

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
            ACTION_CONTROL -> submit { startControl(intent) }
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
            stopControlReader()
            runCatching { accessoryPfd?.close() }
            accessoryPfd = null
            persistent = false
            runCatching { stopForeground(STOP_FOREGROUND_REMOVE) }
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
        if (persistent) {
            // Com o controle persistente, o stream é iniciado por comando
            // `start` no próprio acessório, não por um novo attach.
            Log.d("Camify", "AOA: attach de stream ignorado (controle ativo)")
            return
        }
        val accessory = accessoryFrom(intent) ?: return
        if (sender != null) {
            // Um novo anexo AOA substitui o stream atual. Precisa fechar o
            // fd antigo antes de abrir o novo (o acessório é exclusivo).
            generation++
            releaseStream()
            Status.running = false
            Status.clearError()
        }
        stopControlReader()
        runCatching { accessoryPfd?.close() }
        accessoryPfd = null

        val pfd = openAccessoryWithRetry(accessory) ?: run {
            fail("Não foi possível abrir o acessório USB.")
            return
        }
        startStreaming(
            requestedCamera = intent?.getStringExtra(EXTRA_CAMERA_ID) ?: cameraId,
            requestedMode = intent?.getStringExtra(EXTRA_MODE),
            accessory = pfd
        )
    }

    /**
     * Controle persistente: abre o acessório, envia o handshake de
     * capacidades e mantém o fd aberto lendo comandos `start ...`/`stop` do
     * host. O USB não volta ao MTP entre Iniciar e Parar.
     */
    private fun startControl(intent: Intent?) {
        if (persistent && accessoryPfd != null) {
            Log.d("Camify", "AOA: controle já ativo; attach ignorado")
            return
        }
        if (!enterForeground("Camify pronto")) return
        val accessory = accessoryFrom(intent) ?: run {
            stopSelf()
            return
        }
        if (sender != null) {
            generation++
            releaseStream()
        }
        stopControlReader()
        persistent = true

        val pfd = openAccessoryWithRetry(accessory) ?: run {
            Log.e("Camify", "AOA: não foi possível abrir o acessório para o controle")
            failControl("Não foi possível abrir o acessório USB.")
            return
        }
        accessoryPfd = pfd
        refreshCameras()
        writeProbeHandshake(pfd)
        startControlReader()
        updateIdleNotification()
        Log.d("Camify", "AOA: controle ativo (${cameras.size} câmera(s))")
    }

    private fun writeProbeHandshake(pfd: ParcelFileDescriptor) {
        val default = cameras.firstOrNull { it.facing == Facing.FRONT } ?: cameras.firstOrNull()
        val bytes = Probe.handshake(cameras, default)
        try {
            val out = FileOutputStream(pfd.fileDescriptor)
            out.write(bytes)
            out.flush()
        } catch (t: Throwable) {
            Log.e("Camify", "AOA: falha ao enviar o probe: ${t.message}")
        }
    }

    private fun startControlReader() {
        stopControlReader()
        if (!persistent) return
        val original = accessoryPfd ?: return
        val dup = try {
            original.dup()
        } catch (t: Throwable) {
            Log.e("Camify", "AOA: dup do controle falhou: ${t.message}")
            return
        }
        controlReaderPfd = dup
        controlReading = true
        controlThread = thread(name = "camify-control-reader", isDaemon = true) {
            readControlLoop(dup)
        }
    }

    private fun readControlLoop(dup: ParcelFileDescriptor) {
        try {
            val reader = BufferedReader(InputStreamReader(FileInputStream(dup.fileDescriptor)))
            while (controlReading) {
                val line = reader.readLine() ?: break
                val trimmed = line.trim()
                if (trimmed.isEmpty()) continue
                if (trimmed.startsWith("start")) {
                    val camera = controlField(trimmed, "camera")
                    val mode = controlField(trimmed, "mode")
                    controlReading = false
                    submit { startStreamFromControl(camera, mode) }
                    return
                }
            }
        } catch (_: Throwable) {
            // close/stop ou link caiu
        }
        if (controlReading && persistent) {
            submit { failControl("controle USB encerrado") }
        }
    }

    private fun controlField(line: String, key: String): String? =
        line.split(' ', '\t')
            .firstOrNull { it.startsWith("$key=") }
            ?.substringAfter('=')
            ?.trim()
            ?.takeIf { it.isNotEmpty() }

    private fun stopControlReader() {
        controlReading = false
        val reader = controlReaderPfd
        controlReaderPfd = null
        runCatching { reader?.close() }
        val thread = controlThread
        controlThread = null
        if (thread != null && thread !== Thread.currentThread()) {
            runCatching { thread.join(200) }
        }
    }

    private fun startStreamFromControl(camera: String?, mode: String?) {
        if (!persistent) return
        stopControlReader()
        val pfd = try {
            accessoryPfd?.dup()
        } catch (_: Throwable) {
            null
        }
        if (pfd == null) {
            failControl("Acessório USB indisponível")
            return
        }
        val target = camera
            ?: cameras.firstOrNull { it.facing == Facing.FRONT }?.id
            ?: cameras.firstOrNull()?.id
            ?: cameraId
        startStreaming(target, mode, pfd)
    }

    /** Stream terminou (stop do host/erro) mas o acessório fica aberto. */
    private fun stopStreamAndResumeControl() {
        generation++
        releaseStream()
        Status.running = false
        if (persistent && accessoryPfd != null) {
            updateIdleNotification()
            startControlReader()
        } else {
            stopEverything(notifyHost = false)
        }
    }

    private fun handleStreamError(streamGeneration: Int, message: String) {
        if (streamGeneration != generation) return
        if (persistent) {
            Status.lastError = message
            stopStreamAndResumeControl()
        } else {
            fail(message)
        }
    }

    private fun failControl(message: String) {
        Status.lastError = message
        persistent = false
        stopControlReader()
        runCatching { accessoryPfd?.close() }
        accessoryPfd = null
        stopEverything(notifyHost = false)
    }

    private fun updateIdleNotification() {
        try {
            val manager = getSystemService(NOTIFICATION_SERVICE) as NotificationManager
            manager.notify(NOTIFICATION_ID, buildNotification("Pronto — aguardando o PC"))
        } catch (_: Exception) {
            // Notificação é acessória.
        }
    }

    private fun accessoryFrom(intent: Intent?): UsbAccessory? {
        if (intent == null) return null
        @Suppress("DEPRECATION")
        return intent.getParcelableExtra<UsbAccessory>(EXTRA_ACCESSORY)
    }

    /** O fd do acessório é exclusivo; tenta até o fd antigo fechar. */
    private fun openAccessoryWithRetry(accessory: UsbAccessory): ParcelFileDescriptor? {
        val usb = getSystemService(USB_SERVICE) as? UsbManager ?: return null
        repeat(10) {
            try {
                usb.openAccessory(accessory)?.let { return it }
            } catch (t: Throwable) {
                Log.e("Camify", "AOA: openAccessory falhou: ${t.message}")
            }
            try {
                Thread.sleep(100)
            } catch (_: InterruptedException) {
                return null
            }
        }
        return null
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

        Status.reset()
        launchStream(camera, mode, accessory)
        updateNotification()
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
                // O host pediu para parar; no modo persistente o acessório
                // continua aberto e o serviço volta a ler comandos.
                submit {
                    if (persistent) stopStreamAndResumeControl()
                    else stopEverything(notifyHost = false)
                }
            },
            onError = { message ->
                submit { handleStreamError(streamGeneration, message) }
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
                submit { handleStreamError(streamGeneration, message) }
            }
        )
    } else {
        CameraStreamer(
            context = applicationContext,
            cameraId = camera.id,
            mode = mode,
            sender = frameSender,
            onError = { message ->
                submit { handleStreamError(streamGeneration, message) }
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
        persistent = false
        stopControlReader()
        runCatching { accessoryPfd?.close() }
        accessoryPfd = null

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
