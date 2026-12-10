//! A thin PostgREST client over `ureq`, mirroring the request shape used by the
//! embedding providers in `devctx-embed` (POST + Bearer). Supabase requires both
//! an `apikey` header and an `Authorization: Bearer` header carrying the same
//! key; every request here sets both.

use serde_json::Value;

use crate::error::{Result, SupabaseError};

/// A configured REST client for one Supabase project.
pub struct SupabaseClient {
    /// `{project_url}/rest/v1`, no trailing slash.
    rest: String,
    key: String,
}

impl SupabaseClient {
    /// Build from a project URL (`https://xxxx.supabase.co`) and an API key
    /// (anon or service-role). The REST base is derived from the URL.
    pub fn new(project_url: &str, key: &str) -> Self {
        let rest = format!("{}/rest/v1", project_url.trim_end_matches('/'));
        Self {
            rest,
            key: key.to_string(),
        }
    }

    fn req(&self, method: &str, path: &str) -> ureq::Request {
        ureq::request(method, &format!("{}/{path}", self.rest))
            .set("apikey", &self.key)
            .set("Authorization", &format!("Bearer {}", self.key))
            .set("Content-Type", "application/json")
            .set("Accept", "application/json")
    }

    /// `GET /{table}` with PostgREST query parameters (`select`, `column=eq.x`,
    /// `order`, `limit`, …). Returns the rows as a JSON array.
    pub fn select(&self, table: &str, params: &[(&str, String)]) -> Result<Vec<Value>> {
        let mut req = self.req("GET", table);
        for (k, v) in params {
            req = req.query(k, v);
        }
        let body = send_text(req, None)?;
        as_array(&body)
    }

    /// `POST /{table}` inserting (or, with `upsert`, merging on the primary key)
    /// the given rows. Returns the stored representation.
    pub fn insert(&self, table: &str, rows: Value, upsert: bool) -> Result<Vec<Value>> {
        let prefer = if upsert {
            "return=representation,resolution=merge-duplicates"
        } else {
            "return=representation"
        };
        let req = self.req("POST", table).set("Prefer", prefer);
        let body = send_text(req, Some(rows))?;
        if body.trim().is_empty() {
            return Ok(Vec::new());
        }
        as_array(&body)
    }

    /// `PATCH /{table}?{filters}` with a partial row. Filters are
    /// `(column, "eq.value")` pairs.
    pub fn patch(&self, table: &str, filters: &[(&str, String)], body: Value) -> Result<()> {
        let mut req = self.req("PATCH", table).set("Prefer", "return=minimal");
        for (k, v) in filters {
            req = req.query(k, v);
        }
        send_text(req, Some(body))?;
        Ok(())
    }

    /// `DELETE /{table}?{filters}`.
    pub fn delete(&self, table: &str, filters: &[(&str, String)]) -> Result<()> {
        let mut req = self.req("DELETE", table).set("Prefer", "return=minimal");
        for (k, v) in filters {
            req = req.query(k, v);
        }
        send_text(req, None)?;
        Ok(())
    }

    /// `POST /rpc/{func}` with a JSON argument object. Returns the raw response
    /// value (an array for table-returning functions, a scalar otherwise).
    pub fn rpc(&self, func: &str, args: Value) -> Result<Value> {
        let req = self.req("POST", &format!("rpc/{func}"));
        let body = send_text(req, Some(args))?;
        if body.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&body).map_err(|e| SupabaseError::BadResponse(e.to_string()))
    }

    /// A cheap liveness check: the REST root answers 200 for a valid key.
    pub fn healthy(&self) -> bool {
        self.req("GET", "")
            .query("limit", "0")
            .call()
            .is_ok()
    }
}

/// Send a request (optionally with a JSON body) and return the response body as
/// text. A non-2xx status is turned into [`SupabaseError::Http`], carrying the
/// status and PostgREST's error body, which names the failing column or policy.
fn send_text(req: ureq::Request, body: Option<Value>) -> Result<String> {
    let resp = match body {
        Some(v) => req.send_json(v),
        None => req.call(),
    };
    match resp {
        Ok(r) => r
            .into_string()
            .map_err(|e| SupabaseError::BadResponse(e.to_string())),
        Err(ureq::Error::Status(code, r)) => {
            let detail = r.into_string().unwrap_or_default();
            Err(SupabaseError::Http(format!("HTTP {code}: {detail}")))
        }
        Err(e) => Err(SupabaseError::Http(e.to_string())),
    }
}

fn as_array(body: &str) -> Result<Vec<Value>> {
    match serde_json::from_str::<Value>(body) {
        Ok(Value::Array(a)) => Ok(a),
        Ok(other) => Ok(vec![other]),
        Err(e) => Err(SupabaseError::BadResponse(e.to_string())),
    }
}
