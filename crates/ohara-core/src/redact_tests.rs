//! Tests for [`super::redact`]. Secrets are fake and assembled at run time
//! so no scanner mistakes them for real ones.

use super::redact;

fn fake(parts: &[&str]) -> String {
    parts.concat()
}

fn assert_removed(text: &str, secret: &str) {
    let out = redact(text);
    assert!(!out.contains(secret), "not redacted: {out}");
    assert!(out.contains("[REDACTED]"), "no marker: {out}");
    assert_eq!(redact(&out), out, "not idempotent");
}

#[test]
fn removes_known_token_formats() {
    let body = "a1B2c3D4e5F6g7H8i9J0a1B2c3D4e5F6g7H8i9J0";
    let tokens = [
        fake(&["AK", "IA", "ABCDEFGH12345678"]),
        fake(&["gh", "p_", body]),
        fake(&["github", "_pat_", body]),
        fake(&["gl", "pat-", &body[..20]]),
        fake(&["xo", "xb-", "123456789012-", &body[..12]]),
        fake(&["sk", "_live_", &body[..24]]),
        fake(&["AI", "za", &body[..35]]),
        fake(&["sk", "-proj-", &body[..24]]),
        fake(&["sk", "-ant-", "api03-", &body[..24]]),
        fake(&["sk", "-", &body[..40]]),
        fake(&["np", "m_", &body[..36]]),
    ];
    for token in tokens {
        assert_removed(&format!("+let value = call(\"{token}\");\n"), &token);
    }
}

#[test]
fn removes_jwts_and_bearer_tokens() {
    let jwt = fake(&[
        "ey",
        "JhbGciOiJIUzI1NiJ9.",
        "ey",
        "JzdWIiOiIxMjM0In0.",
        "c2lnbmF0dXJl",
    ]);
    assert_removed(&format!("+let session = \"{jwt}\";\n"), &jwt);
    assert_removed(&format!("+use session_{jwt} here\n"), &jwt);
    let opaque = fake(&["zqLm4", "9fK2", "xT7vQ", "b81Wd", "03NcR"]);
    assert_removed(
        &format!("+curl -H \"Authorization: Bearer {opaque}\" https://x.test\n"),
        &opaque,
    );
    for line in [
        "+// send it as Bearer authentication_credentials_here\n",
        "+format!(\"Bearer {token}\")\n",
        "+`Bearer ${session.accessToken}`\n",
    ] {
        assert_eq!(redact(line), line);
    }
}

#[test]
fn removes_url_passwords_and_keeps_the_rest() {
    let out = redact("+db = postgres://admin:hunter2@db.local:5432/app\n");
    assert_eq!(out, "+db = postgres://admin:[REDACTED]@db.local:5432/app\n");
}

#[test]
fn removes_literals_assigned_to_secret_names() {
    let secret = fake(&["zqLm4", "9fK2", "xT7vQ"]);
    for line in [
        "PAYMENTS_API_KEY={}",
        "+PAYMENTS_API_KEY={}",
        "-export DB_PASSWORD={}",
        " AWS_SECRET_ACCESS_KEY={}",
        "docker run -e API_TOKEN={} image",
        "const API_KEY: &str = \"{}\";",
        "password = '{}'",
        "  \"client_secret\": \"{}\",",
        "config[\"apiKey\"] = `{}`",
        "'password' => '{}'",
        "const authToken: string = \"{}\";",
        "+  password: {}",
        "spring.datasource.password={}",
    ] {
        let text = line.replace("{}", &secret);
        assert_removed(&text, &secret);
        assert_eq!(redact(&text), line.replace("{}", "[REDACTED]"));
    }
}

/// Git repeats an earlier line of the file after `@@ ... @@`, cut at 80 bytes.
#[test]
fn removes_secrets_from_hunk_header_context() {
    let secret = fake(&["zqLm4", "9fK2", "xT7vQ"]);
    for line in [
        "@@ -9,7 +9,7 @@ password: {}\n context\n",
        "@@ -9 +9 @@ spring.datasource.password={}\n",
        "@@ -9,7 +9,7 @@ const API_KEY: &str = \"{}\n",
    ] {
        let text = line.replace("{}", &secret);
        assert_removed(&text, &secret);
        assert_eq!(redact(&text), line.replace("{}", "[REDACTED]"));
    }
    for line in [
        "@@ -1,2 +1,2 @@ fn parse(token: &str) -> Token {\n",
        "@@ -1,2 +1,2 @@ password: String,\n",
    ] {
        assert_eq!(redact(line), line);
    }
}

#[test]
fn leaves_ordinary_code_alone() {
    for line in [
        "token = parser.next_token()",
        "let token = self.tokens[0];",
        "TOKEN=next_token()",
        "password: String,",
        "+    password: String",
        "    secret_key: Option<SecretKey>",
        "api_key = env(\"X\")",
        "api_key = os.environ.get(\"PAYMENTS_API_KEY\")",
        "API_KEY = os.environ",
        "const TOKEN_HEADER = \"x-auth-token\";",
        "const TOKEN_KEY: &str = \"auth_token\";",
        "password = \"\"",
        "password = \"${DB_PASSWORD}\"",
        "Token::Plus => token = \"+\",",
        "token: \"identifier\",",
        "[aux_sym_string_literal_token1] = \"string_literal_token1\",",
        "max_tokens = \"4096\"",
        "MAX_TOKEN=100000",
        "SECRET=None",
        "export API_KEY=$API_KEY",
        "password: self.password.clone(),",
        "token_url = \"https://example.com/oauth/token\"",
        "\"password\": \"Password is required\"",
        "postgres://{user}:{password}@{host}/db",
        "https://user@example.com/repo.git",
        "<div class=\"sk-fading-circle-container-large-dot\">",
        "if line.starts_with(\"-----BEGIN PRIVATE KEY-----\") {\n    count += 1;\n}",
    ] {
        assert_eq!(redact(line), line);
    }
}

#[test]
fn removes_private_key_blocks_and_keeps_diff_prefixes() {
    let begin = fake(&["-----BEGIN RSA ", "PRIVATE KEY-----"]);
    let end = fake(&["-----END RSA ", "PRIVATE KEY-----"]);
    let diff = format!("+{begin}\n+MIIEfakefake+/12\n+abcd==\n+{end}\n context\n");
    let expected = format!("+{begin}\n+[REDACTED]\n+[REDACTED]\n+{end}\n context\n");
    assert_eq!(redact(&diff), expected);
}

#[test]
fn removes_key_blocks_cut_off_at_either_end() {
    let begin = fake(&["-----BEGIN OPENSSH ", "PRIVATE KEY-----"]);
    let end = fake(&["-----END OPENSSH ", "PRIVATE KEY-----"]);
    assert_removed(&format!("-{begin}\n-b3BlbnNzaFAKE\n"), "b3BlbnNzaFAKE");
    assert_removed(&format!(" b3BlbnNzaFAKE\n {end}\n"), "b3BlbnNzaFAKE");
}

#[test]
fn removes_a_key_escaped_onto_one_line() {
    let begin = fake(&["-----BEGIN ", "PRIVATE KEY-----"]);
    let end = fake(&["-----END ", "PRIVATE KEY-----"]);
    let line = format!("\"private_key\": \"{begin}\\nMIIEfakefakefakefake\\n{end}\\n\"");
    assert_removed(&line, "MIIEfakefake");
}

/// A backtracking or quadratic matcher would not finish on these.
#[test]
fn handles_large_minified_lines() {
    for unit in ["password=", "a.a.", "://a:", "token:\"", "SECRET=a."] {
        let text = unit.repeat(200_000);
        redact(&text);
    }
}

#[test]
fn removes_url_passwords_that_start_percent_encoded() {
    let out = redact("postgres://user:%40hunter2@db.local/app");
    assert_eq!(out, "postgres://user:[REDACTED]@db.local/app");
    let slots = "postgres://%s:%s@host/db postgres://%(user)s:%(password)s@host/db";
    assert_eq!(redact(slots), slots);
}

#[test]
fn removes_every_key_escaped_onto_one_line() {
    let begin = fake(&["-----BEGIN ", "PRIVATE KEY-----"]);
    let end = fake(&["-----END ", "PRIVATE KEY-----"]);
    let line = format!(
        "[\"{begin}\\nMIIEfirstfakefakefake\\n{end}\",\"{begin}\\nMIIEsecondfakefakefake\\n{end}\"]"
    );
    assert_removed(&line, "MIIEfirstfake");
    assert_removed(&line, "MIIEsecondfake");
}

/// A diff can touch a key in several places, and git repeats key lines in
/// the hunk headers.
#[test]
fn removes_key_material_from_every_hunk_of_a_key() {
    let begin = fake(&["-----BEGIN RSA ", "PRIVATE KEY-----"]);
    let end = fake(&["-----END RSA ", "PRIVATE KEY-----"]);
    let middle = "@@ -9 +9 @@ headerFakeOne\n-middleFakeOld\n+middleFakeNew\n";
    let first = format!("@@ -1,2 +1,2 @@\n {begin}\n-firstFake\n");
    let last = format!("@@ -20,2 +20,2 @@ headerFakeTwo\n lastFake\n {end}\n fn main() {{}}\n");
    for diff in [
        format!("{first}{middle}{last}"),
        format!("{first}{middle}"),
        format!("{middle}{last}"),
    ] {
        let out = redact(&diff);
        assert!(!out.contains("Fake"), "{out}");
        assert_eq!(redact(&out), out, "not idempotent");
        assert_eq!(out.lines().count(), diff.lines().count());
        assert!(out.contains("@@ -9 +9 @@"), "{out}");
    }
    assert!(redact(&last).contains("fn main() {}"));
}
