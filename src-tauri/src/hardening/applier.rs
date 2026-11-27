use crate::hardening::tasks::HardeningTask;

pub fn validate_task_before_apply(task: &HardeningTask) -> Result<(), String> {
    let os = crate::hardening::detector::detect_os();
    if !task.platform.contains(&os) && !task.platform.contains(&"all".to_string()) {
        return Err(format!("Task '{}' is not applicable to {}", task.name, os));
    }
    Ok(())
}
