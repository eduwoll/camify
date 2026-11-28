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
import java.io.InputStream
import java.io.InputStreamReader
import java.io.OutputStream
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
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
        /** Servidor Wi-Fi: aguarda `probe`/`start` do PC na porta do protocolo. */
        const val ACTION_WIFI = "com.camify.app.action.WIFI"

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
    /** Servidor TCP do modo Wi-Fi (null quando o AOA está ativo). */
    private var wifiServer: ServerSocket? = null
    private var wifiThread: Thread? = null
    @Volatile private var wifiListening = false
    /** Sessão Wi-Fi atual; sinaliza ao accept loop que ela terminou. */
    @Volatile private var wifiSessionDone: CountDownLatch? = null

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
            ACTION_WIFI -> submit { startWifi() }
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
            stopWifiServer()
            runCatching { accessoryPfd?.close() }
            accessoryPfd = null
            persistent = false
            runCatching { stopForeground(STOP_FOREGROUND_REMOVE) }
            Status.running = false
            Status.transport = ""
            Status.wifiListening = false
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
        // O USB tem prioridade: desliga o servidor Wi-Fi antes de abrir o fd.
        stopWifiServer()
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
        // O acessório AOA substitui o listener Wi-Fi.
        stopWifiServer()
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

    // ------------------------------------------------------------------
    // Wi-Fi (TCP direto)
    // ------------------------------------------------------------------

    /**
     * Abre o servidor Wi-Fi e fica aguardando o PC.
     *
     * Cada conexão é independente: `probe` devolve só as capacidades;
     * `start camera=… mode=…` inicia a sessão naquele socket. Quando a sessão
     * termina, o app volta a aceitar conexões (não desliga o serviço).
     */
    private fun startWifi() {
        if (stopping) return
        if (persistent || accessoryPfd != null || sender != null) {
            Log.d("Camify", "Wi-Fi ignorado: transporte USB ativo")
            return
        }
        if (wifiListening) return
        if (!enterForeground("Wi-Fi — aguardando o PC")) return

        val server = try {
            ServerSocket().apply {
                reuseAddress = true
                bind(InetSocketAddress(Protocol.PORT))
            }
        } catch (t: Throwable) {
            Status.lastError = "Falha ao abrir a porta ${Protocol.PORT}: ${t.message}"
            Log.e("Camify", "Wi-Fi: falha ao abrir a porta: ${t.message}")
            stopEverything(notifyHost = false)
            return
        }

        wifiServer = server
        wifiListening = true
        Status.wifiListening = true
        Status.wifiPort = Protocol.PORT
        Status.running = false
        Status.transport = ""
        updateIdleNotification()
        wifiThread = thread(name = "camify-wifi", isDaemon = true) {
            wifiAcceptLoop(server)
        }

        val ip = WifiIp.addresses().firstOrNull()?.address ?: "sem IPv4"
        Log.d("Camify", "Wi-Fi: escutando em $ip:${Protocol.PORT}")
    }

    private fun wifiAcceptLoop(server: ServerSocket) {
        while (wifiListening) {
            val client = try {
                server.accept()
            } catch (t: Throwable) {
                if (wifiListening) {
                    Log.e("Camify", "Wi-Fi: accept falhou: ${t.message}")
                }
                break
            }
            try {
                handleWifiClient(client)
            } catch (t: Throwable) {
                Log.w("Camify", "Wi-Fi: conexão encerrada: ${t.message}")
            } finally {
                runCatching { client.close() }
            }
        }
        if (wifiListening) {
            // Servidor caiu sem pedido de parada: não deixa o app preso.
            Log.w("Camify", "Wi-Fi: servidor encerrado inesperadamente")
            statusErrorAndStop("servidor Wi-Fi encerrado")
        }
    }

    private fun handleWifiClient(client: Socket) {
        client.tcpNoDelay = true
        client.soTimeout = 10_000
        val input = client.getInputStream()
        val line = readCommandLine(input) ?: return
        val trimmed = line.trim()
        if (trimmed.isEmpty()) return

        if (trimmed.equals(Probe.MODE_PROBE, ignoreCase = true)) {
            refreshCameras()
            writeProbeHandshake(client.getOutputStream())
            return
        }

        if (!trimmed.startsWith("start")) {
            Log.w("Camify", "Wi-Fi: comando ignorado: $trimmed")
            return
        }

        val camera = controlField(trimmed, "camera")
        val mode = controlField(trimmed, "mode")
        client.soTimeout = 0

        val done = CountDownLatch(1)
        submitWifiSession(client, camera, mode, done)
        while (wifiListening) {
            try {
                if (done.await(1, TimeUnit.SECONDS)) break
            } catch (_: InterruptedException) {
                break
            }
        }
    }

    /** Lê uma linha de comando UTF-8 sem buffers que consumam o stream. */
    private fun readCommandLine(input: InputStream, limit: Int = 512): String? {
        val builder = StringBuilder()
        while (true) {
            val value = input.read()
            if (value < 0) return if (builder.isEmpty()) null else builder.toString()
            if (value == '\n'.code) break
            if (value != '\r'.code) builder.append(value.toChar())
            if (builder.length > limit) return null
        }
        return builder.toString()
    }

    /** Inicia a sessão Wi-Fi na thread de controle; devolve se o stream abriu. */
    private fun submitWifiSession(
        client: Socket,
        camera: String?,
        mode: String?,
        done: CountDownLatch
    ): Boolean = try {
        control.submit<Boolean> {
            synchronized(transitionLock) {
                if (destroyed || !wifiListening) {
                    false
                } else {
                    wifiSessionDone = done
                    startStreaming(
                        requestedCamera = camera ?: defaultCameraId(),
                        requestedMode = mode,
                        accessory = null,
                        socket = client
                    )
                    if (sender == null) {
                        finishWifiSession()
                        false
                    } else {
                        true
                    }
                }
            }
        }.get()
    } catch (t: Throwable) {
        Log.e("Camify", "Wi-Fi: falha ao iniciar a sessão: ${t.message}")
        finishWifiSession()
        false
    }

    private fun defaultCameraId(): String =
        cameras.firstOrNull { it.facing == Facing.FRONT }?.id
            ?: cameras.firstOrNull()?.id
            ?: cameraId

    private fun finishWifiSession() {
        wifiSessionDone?.countDown()
        wifiSessionDone = null
    }

    /** Fecha o listener/e sessão Wi-Fi sem tocar no AOA. */
    private fun stopWifiServer() {
        wifiListening = false
        Status.wifiListening = false
        val server = wifiServer
        wifiServer = null
        runCatching { server?.close() }
        finishWifiSession()
        val worker = wifiThread
        wifiThread = null
        if (worker != null && worker !== Thread.currentThread()) {
            runCatching { worker.join(500) }
        }
    }

    private fun stopStreamAndResumeWifi() {
        generation++
        releaseStream()
        Status.running = false
        Status.transport = ""
        if (wifiListening) {
            updateIdleNotification()
        } else {
            stopEverything(notifyHost = false)
        }
    }

    private fun statusErrorAndStop(message: String) {
        Status.lastError = message
        stopEverything(notifyHost = false)
    }

    private fun writeProbeHandshake(pfd: ParcelFileDescriptor) {
        try {
            writeProbeHandshake(FileOutputStream(pfd.fileDescriptor))
        } catch (t: Throwable) {
            Log.e("Camify", "AOA: falha ao enviar o probe: ${t.message}")
        }
    }

    private fun writeProbeHandshake(out: OutputStream) {
        val default = cameras.firstOrNull { it.facing == Facing.FRONT } ?: cameras.firstOrNull()
        val bytes = Probe.handshake(cameras, default)
        try {
            out.write(bytes)
            out.flush()
        } catch (t: Throwable) {
            Log.e("Camify", "falha ao enviar o probe: ${t.message}")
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
        when {
            persistent -> {
                Status.lastError = message
                stopStreamAndResumeControl()
            }
            wifiListening -> {
                Status.lastError = message
                stopStreamAndResumeWifi()
            }
            else -> fail(message)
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
        val text = if (wifiListening) {
            val ip = WifiIp.addresses().firstOrNull()?.address
            if (ip != null) {
                "Wi-Fi — $ip:${Protocol.PORT}"
            } else {
                "Wi-Fi — sem endereço IPv4"
            }
        } else {
            "Pronto — aguardando o PC"
        }
        try {
            val manager = getSystemService(NOTIFICATION_SERVICE) as NotificationManager
            manager.notify(NOTIFICATION_ID, buildNotification(text))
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
        accessory: ParcelFileDescriptor? = null,
        socket: Socket? = null
    ) {
        if (sender != null) return
        stopping = false
        if (socket == null) stopWifiServer()

        // Precisa entrar em foreground rapidamente. Se o sistema recusar
        // (por exemplo, permissão de câmera revogada), encerra sem crash.
        if (!enterForeground("Iniciando câmera…")) return
        if (!checkCameraPermission()) return

        refreshCameras()
        val camera = resolveCamera(requestedCamera) ?: run {
            failStream("Nenhuma câmera disponível")
            return
        }
        val mode = resolveMode(camera, requestedMode) ?: run {
            failStream("Nenhum modo compatível com ${camera.label}")
            return
        }

        Status.reset()
        launchStream(camera, mode, accessory, socket)
        updateNotification()
    }

    /** Cria sender + source para o modo pedido e inicia a transmissão. */
    private fun launchStream(
        camera: CameraInfo,
        mode: Mode,
        accessory: ParcelFileDescriptor? = null,
        socket: Socket? = null
    ) {
        cameraId = camera.id
        Status.cameraId = camera.id
        Status.cameraLabel = camera.label
        Status.modeLabel = mode.label
        Status.modeId = mode.id
        Status.transport = if (socket != null) {
            Status.TRANSPORT_WIFI
        } else {
            Status.TRANSPORT_USB
        }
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
                // continua aberto e o serviço volta a ler comandos. No Wi-Fi
                // o servidor continua aceitando novas conexões. Um stop
                // atrasado de uma sessão antiga não pode parar a atual.
                submit {
                    if (streamGeneration != generation) return@submit
                    when {
                        persistent -> stopStreamAndResumeControl()
                        wifiListening -> stopStreamAndResumeWifi()
                        else -> stopEverything(notifyHost = false)
                    }
                }
            },
            onError = { message ->
                submit { handleStreamError(streamGeneration, message) }
            },
            accessory = accessory,
            wifiSocket = socket
        )
        sender = frameSender

        try {
            frameSender.start()
        } catch (t: Throwable) {
            failStream("Falha ao iniciar o transporte: ${t.message ?: t.javaClass.simpleName}")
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
        failStream("Permissão de câmera não concedida")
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

    /** Falha de início de stream: no Wi-Fi mantém o servidor aceitando. */
    private fun failStream(message: String) {
        Log.e("Camify", "falha no stream: $message")
        Status.lastError = message
        if (wifiListening) {
            stopStreamAndResumeWifi()
        } else {
            stopEverything()
        }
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
        Status.transport = ""
        finishWifiSession()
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
        stopWifiServer()
        runCatching { accessoryPfd?.close() }
        accessoryPfd = null
        Status.wifiListening = false
        Status.transport = ""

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
        val prefix = if (Status.transport == Status.TRANSPORT_WIFI) "Wi-Fi · " else ""
        val text = "$prefix${Status.cameraLabel} · ${Status.modeLabel}"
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
