//! Guarda del unit de systemd del broker (#67, H2): el unit tiene que seguir
//! declarando lo que el código del broker da por sentado.

const UNIT: &str = include_str!("../../packaging/vasak-assistant-broker.service");

/// Las líneas que no son comentario, sin espacios en los bordes.
fn directives() -> Vec<&'static str> {
    UNIT.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

#[test]
fn el_unit_del_broker_toma_el_state_directory_de_systemd() {
    // Sin `StateDirectory=`, `$STATE_DIRECTORY` no se exporta y la ruta de
    // `provider.json` cae a `XDG_STATE_HOME`, que una app confinada podría inyectar.
    assert!(directives().contains(&"StateDirectory=vasak-assistant"));
}

#[test]
fn el_unit_del_broker_conserva_el_unset_de_vasak_config_path() {
    // Se borran los dos overrides que una app confinada podría plantar en el entorno
    // de la sesión: el de la config y el del binario `ant` (login web, sólo pruebas).
    assert!(directives().contains(&"UnsetEnvironment=VASAK_CONFIG_PATH VASAK_ANT_BIN"));
}
