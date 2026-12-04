//! Track unverified caller identities for mutation attribution, not authentication.

use std::{collections::HashMap, sync::Mutex};

/// A caller-supplied identity that may match a user in the cloned database.
#[derive(Clone, Debug)]
pub(super) enum Claim {
    Human(String),
    Script(String),
}

/// Keep placeholder session tokens and their unverified identity claims in memory.
#[derive(Default)]
pub(super) struct Sessions {
    state: Mutex<SessionState>,
}

/// Store per-server tokens without retaining passwords or API keys.
#[derive(Default)]
struct SessionState {
    claims: HashMap<String, Option<Claim>>,
}

impl Sessions {
    /// Resolve a caller's asserted name or a previously issued placeholder token.
    pub(super) fn resolve(
        &self,
        login: Option<&str>,
        script: Option<&str>,
        token: Option<&str>,
    ) -> Result<Option<Claim>, &'static str> {
        if let Some(login) = login.filter(|value| !value.is_empty()) {
            return Ok(Some(Claim::Human(login.to_owned())));
        }
        if let Some(script) = script.filter(|value| !value.is_empty()) {
            return Ok(Some(Claim::Script(script.to_owned())));
        }
        let state = self
            .state
            .lock()
            .map_err(|_| "Session state is unavailable")?;
        Ok(token
            .and_then(|token| state.claims.get(token))
            .cloned()
            .flatten())
    }

    /// Issue a server-local token that preserves a claim but grants no authentication.
    pub(super) fn issue(&self, claim: Option<Claim>) -> Result<String, &'static str> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "Session state is unavailable")?;
        loop {
            let mut random = [0_u8; 16];
            getrandom::fill(&mut random).map_err(|_| "Session token generation failed")?;
            let suffix = random
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            let token = format!("fake-sg-unauthenticated-{suffix}");
            if !state.claims.contains_key(&token) {
                state.claims.insert(token.clone(), claim);
                return Ok(token);
            }
        }
    }
}
