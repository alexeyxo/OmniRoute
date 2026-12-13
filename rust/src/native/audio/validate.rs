use super::*;

pub(super) fn check(path: &str, v: &Value) -> Result<(), String> {
    let sound = path == "/sound-generation";
    let plan = path == "/music/plan";
    let field = |key: &str, schema: Value, required: bool, nullable: bool| {
        let value = v.get(key);
        if (!required && value.is_none()) || (nullable && value.is_some_and(Value::is_null)) {
            return Ok(());
        }
        validation::field(&schema, value)
            .map(|_| ())
            .map_err(|e| format!("{key}: {e}"))
    };
    if !v.is_object() {
        return Err(format!(
            ": Invalid input: expected object, received {}",
            validation::kind(Some(v))
        ));
    }
    if sound {
        field("text", json!({"type":"string","minLength":1}), true, false)?;
    } else {
        field(
            "prompt",
            json!({"type":"string","minLength":1,"maxLength":4100}),
            plan,
            !plan,
        )?;
        if !plan {
            field("composition_plan", json!({"type":"object"}), false, true)?
        }
    }
    field(
        "model_id",
        json!({"type":"string","minLength":1}),
        false,
        true,
    )?;
    if sound {
        field(
            "duration_seconds",
            json!({"type":"number","maximum":30}),
            false,
            true,
        )?;
        if v["duration_seconds"].as_f64().is_some_and(|d| d < 0.5) {
            return Err("duration_seconds: Too small: expected number to be >=0.5".into());
        }
        field(
            "prompt_influence",
            json!({"type":"number","minimum":0,"maximum":1}),
            false,
            true,
        )?;
        field("loop", json!({"type":"boolean"}), false, false)?;
    } else {
        field(
            "music_length_ms",
            json!({"type":"integer","minimum":3000,"maximum":600000}),
            false,
            true,
        )?;
        if plan {
            field(
                "source_composition_plan",
                json!({"type":"object"}),
                false,
                true,
            )?
        } else {
            for key in ["force_instrumental", "respect_sections_durations"] {
                field(key, json!({"type":"boolean"}), false, false)?
            }
            field(
                "seed",
                json!({"type":"integer","minimum":0,"maximum":2147483647}),
                false,
                true,
            )?;
            if v["prompt"].is_null() == v["composition_plan"].is_null() {
                return Err(": Provide exactly one of prompt or composition_plan".into());
            }
        }
    }
    Ok(())
}
