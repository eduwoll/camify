//! Integração com o `adb`: estado do aparelho, port forward e launch do app.
//!
//! Todos os comandos são executados como processos externos; nunca usamos
//! shell intermediário, então o serial e a porta não passam por interpolação.

use std::process::{Command, Output};

/// Monta `adb [-s serial]`.
fn adb(device: &Option<String>) -> Command {
    let mut command = Command::new("adb");
    if let Some(serial) = device {
        command.arg("-s").arg(serial);
    }
    command
}

/// Texto combinado de stderr/stdout para mensagens de erro.
fn output_text(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if text.is_empty() {
        "(sem saída)".to_string()
    } else {
        text.to_string()
    }
}

/// Verifica `adb get-state` e exige o estado `device`.
///
/// Retorna o estado em caso de sucesso ou uma mensagem explicativa.
pub fn state(device: &Option<String>) -> Result<String, String> {
    let output = adb(device)
        .arg("get-state")
        .output()
        .map_err(|e| format!("não foi possível executar `adb`: {e}"))?;

    if !output.status.success() {
        return Err(format!(
            "`adb get-state` falhou: {}. Verifique o cabo, a depuração USB e \
             `adb devices`.",
            output_text(&output)
        ));
    }

    let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if state != "device" {
        return Err(format!(
            "aparelho em estado {state:?} (esperado \"device\"). Autorize a \
             depuração USB no celular ou verifique `adb devices`."
        ));
    }
    Ok(state)
}

/// Executa `adb [-s serial] forward tcp:PORT tcp:PORT`.
pub fn forward(device: &Option<String>, port: u16) -> Result<(), String> {
    let spec = format!("tcp:{port}");
    let output = adb(device)
        .arg("forward")
        .arg(&spec)
        .arg(&spec)
        .output()
        .map_err(|e| format!("não foi possível executar `adb forward`: {e}"))?;

    if !output.status.success() {
        return Err(format!(
            "`adb forward {spec} {spec}` falhou: {}",
            output_text(&output)
        ));
    }
    Ok(())
}

/// Executa `adb [-s serial] reverse tcp:PORT tcp:PORT` (aparelho -> host).
///
/// Usado só pelo probe de capacidades: o PC escuta e o app conecta.
pub fn reverse(device: &Option<String>, port: u16) -> Result<(), String> {
    let spec = format!("tcp:{port}");
    let output = adb(device)
        .arg("reverse")
        .arg(&spec)
        .arg(&spec)
        .output()
        .map_err(|e| format!("não foi possível executar `adb reverse`: {e}"))?;

    if !output.status.success() {
        return Err(format!(
            "`adb reverse {spec} {spec}` falhou: {}",
            output_text(&output)
        ));
    }
    Ok(())
}

/// Remove o `adb reverse` criado para o probe.
pub fn remove_reverse(device: &Option<String>, port: u16) -> Result<(), String> {
    let spec = format!("tcp:{port}");
    let output = adb(device)
        .arg("reverse")
        .arg("--remove")
        .arg(&spec)
        .output()
        .map_err(|e| format!("não foi possível executar `adb reverse --remove`: {e}"))?;

    if !output.status.success() {
        return Err(format!(
            "`adb reverse --remove {spec}` falhou: {}",
            output_text(&output)
        ));
    }
    Ok(())
}

/// Inicia a Activity apenas com o extra `probePort` (sem autostart).
pub fn launch_probe(device: &Option<String>, port: u16) -> Result<(), String> {
    let mut command = adb(device);
    command.args([
        "shell",
        "am",
        "start",
        "-f",
        "0x20000000", // FLAG_ACTIVITY_SINGLE_TOP: entrega em onNewIntent
        "-n",
        "com.camify.app/.MainActivity",
        "--ei",
        "probePort",
        &port.to_string(),
    ]);
    check_am_start(&mut command, "probe")
}

/// Inicia a Activity principal do app já em modo autostart.
///
/// O app trata `mode` em runtime (ACTION_SET_MODE) e derruba o socket, então
/// não é preciso force-stop: reenviar o mesmo modo é idempotente.
pub fn launch(
    device: &Option<String>,
    mode: Option<&str>,
    camera: Option<&str>,
) -> Result<(), String> {
    let mut command = adb(device);
    command.args([
        "shell",
        "am",
        "start",
        "-f",
        "0x20000000", // FLAG_ACTIVITY_SINGLE_TOP: entrega em onNewIntent
        "-n",
        "com.camify.app/.MainActivity",
        "--ez",
        "autostart",
        "true",
    ]);
    if let Some(mode) = mode {
        command.args(["--es", "mode", mode]);
    }
    if let Some(camera) = camera {
        command.args(["--es", "camera", camera]);
    }
    check_am_start(&mut command, "stream")
}

/// Executa o `am start` e valida a saída (pode retornar 0 mesmo com erro).
fn check_am_start(command: &mut Command, context: &str) -> Result<(), String> {
    let output = command
        .output()
        .map_err(|e| format!("não foi possível executar `adb shell am start`: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    // `am start` pode retornar 0 mesmo com erro no texto da saída.
    let combined = format!("{stdout}{stderr}");
    if !output.status.success() || combined.to_ascii_lowercase().contains("error") {
        return Err(format!(
            "`adb shell am start` ({context}) falhou: {}. O APK do Camify está instalado?",
            output_text(&output)
        ));
    }

    let text = stdout.trim();
    if !text.is_empty() {
        println!("[adb] {text}");
    }
    Ok(())
}
