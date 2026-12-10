use super::*;
use crate::env::MapEnv;
use crate::paths::Paths;
use crate::settings::Overrides;

fn redact(text: &str) -> String {
    Redactor::new().redact(text).into_owned()
}

/// Sample tokens are assembled at run time so that no credential-shaped
/// literal sits in the source for a secret scanner to trip over.
fn token(parts: &[&str]) -> String {
    parts.concat()
}

fn assert_untouched(text: &str) {
    let out = Redactor::new().redact(text);
    assert_eq!(out, text);
    assert!(matches!(out, Cow::Borrowed(_)), "{text:?} was copied");
}

#[test]
fn structural_tokens() {
    for (name, input) in [
        ("openai", "key is sk-abcdefghij1234567890ABCDEF here"),
        ("anthropic", "sk-ant-api03-abcdefghij1234567890"),
        // Split so that secret scanners do not take the fixture for a key.
        (
            "google",
            concat!("AIza", "SyA1234567890abcdefghijklmnopqrstuv"),
        ),
        ("github", "ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
        ("aws", "AKIAIOSFODNN7EXAMPLE"),
        ("bearer", "Authorization: Bearer abcdef123456.ghijkl"),
        (
            "jwt",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N",
        ),
    ] {
        assert!(contains_mask(&redact(input)), "{name}: {}", redact(input));
    }
    assert_eq!(
        redact("key is sk-abcdefghij1234567890ABCDEF here"),
        "key is «REDACTED» here"
    );
    assert_eq!(
        redact("Authorization: Bearer abcdef123456.ghijkl"),
        "Authorization: Bearer «REDACTED»"
    );
}

#[test]
fn assignments() {
    let out =
        redact(r#"OPENAI_API_KEY=sk-secretvalue123456 and ANTHROPIC_API_KEY: "topsecrettoken99""#);
    assert!(
        !out.contains("sk-secretvalue123456") && !out.contains("topsecrettoken99"),
        "{out}"
    );
    assert_eq!(
        out,
        r#"OPENAI_API_KEY=«REDACTED» and ANTHROPIC_API_KEY: "«REDACTED»""#
    );
}

#[test]
fn env_value() {
    let env = MapEnv::new().with("MY_SERVICE_TOKEN", "abc123-very-secret-value");
    let fixture = tempfile::tempdir().unwrap();
    let settings = Settings::load(&Paths::at(fixture.path()), &env, &Overrides::default()).unwrap();
    let redactor = Redactor::for_session(&env, &settings);
    assert_eq!(
        redactor.redact("the token leaked: abc123-very-secret-value end"),
        "the token leaked: «REDACTED» end"
    );
}

#[test]
fn private_key_block() {
    let out =
        redact("-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----");
    assert_eq!(out, MASK);
}

#[test]
fn no_false_positive_on_plain_text() {
    assert_untouched("just a normal sentence about building software");
    assert_untouched("");
}

#[test]
fn a_key_in_a_message_is_masked_and_the_rest_survives() {
    let out = redact("my key is sk-abcdefghij1234567890ABCD please help");
    assert_eq!(out, "my key is «REDACTED» please help");
    assert_eq!(redact("sk-abcdefghij1234567890ABCD\n"), "«REDACTED»\n");
}

#[test]
fn ordinary_code_and_prose_come_through_untouched() {
    for text in [
        "token := parseToken(x)",
        "max_tokens: 8192",
        r#"author: "Jane Doe""#,
        "MaxTokens:   config.MaxTokens(),",
        "token := getToken()",
        "author: Jane Doe",
        "the bearer authentication scheme",
        "task-force-sk-abcdefghijklmnopqrstu",
        "max_tokens = 4096",
        "token := parser.Next()",
        r#"if password == "":"#,
        r#"SECRET_KEY = os.environ["SECRET_KEY"]"#,
        "Bearer authentication is used here",
        "XAKIAIOSFODNN7EXAMPLEX",
        "Token: abc def",
        "token: string;",
        "password: str = Field(default=None)",
        "const token = await getToken();",
        "apiKey: process.env.OPENAI_API_KEY,",
        "api_key = settings.api_key",
        "token = other_token",
        "secret: SecretStr",
        "password: Sha256Hash,",
        "let auth = &request.auth;",
        r#"export GH_TOKEN="$(gh auth token)""#,
        "curl -u \"$USER:$PASSWORD\" https://$USER:$TOKEN@example.com/x",
        "GOOGLE_APPLICATION_CREDENTIALS=/home/me/key.json",
        r#""token": "The access token for the API""#,
        "token_type: bearer",
        "auth: oauth2",
        "secret_name: my-app-secret-0001",
        "password: ********",
        "api_key: <your-key-here>",
        "DEBUG_TOKEN=true",
        "MAX_TOKEN=4096",
        "see https://example.com:8443/path and mail me@example.com",
        "git clone ssh://git@github.com:22/org/repo.git",
        "sk-learn-compatible-estimator",
        "the eyJ prefix of a token",
        "SSH_AUTH_SOCK=/tmp/ssh-XXXX/agent.123",
        r"SSH_KEY_PASSPHRASE=C:\Users\me\passphrase.txt",
        r#"X_API_KEY = "X-API-Key""#,
        r#"OTP_CREDENTIALS = "otp-credentials""#,
        "aws_access_key = 'aws_access_key_id'",
        r#""kSCPropNetL2TPIPSecSharedSecret": "kSCPropNetL2TPIPSecSharedSecret","#,
        r#"MSG_USERAUTH_GSSAPI_TOKEN: "userauth-gssapi-token","#,
        r#"b"associateToNetwork:password:error:","#,
        r#"api_key="my-anthropic-api-key","#,
        "anthropic_api_key: sk-ant-EXAMPLE",
        "capabilities = 'LOGINDISABLED AUTH=CRAM-MD5'",
        r#"serverAuth = "1.3.6.1.5.5.7.3.1""#,
        "must be `urn:ietf:params:oauth:token-type:saml2` here",
        "DB_PASSWORD=12345678",
        r#"_SK_SSH_ECDSA_NISTP256 = b"sk-ecdsa-sha2-nistp256@openssh.com""#,
        "host sk-joule-office-4250.its",
        "ARM64_FEATURE_HASPAUTH = AARCH64_FEATURE_HASPAUTH,",
        "set `pad_token=eos_token` first",
        "t.ProgressType=t.ProgressToken=t.createMessageConnection=t.NullLogger=void 0;",
        r#"a.credentials=this.crossOrigin==="anonymous"?"same-origin":"include""#,
        r#"A.auth=A.password?A.username+":"+A.password:A.username}"#,
        r#"{regex:/\$\{(?:If|Else)\}/i,token:"variable-2",indent:true}"#,
        r#""@verdaccio/auth": 8.0.0-next-8.1"#,
        // Identifiers and numeric constants assigned to secret-named
        // variables.
        "var rsaPrivateKey = test1024Key",
        "signingKey = ed25519Key",
        "secretKey = aes256Key",
        "encryption_key = aes256gcm",
        "secret_key: x25519_secret,",
        "private_key: p256_key,",
        "sign(data, private_key=ed25519_key)",
        "PASSWORD  = 0x11a1,",
        "STATUS_WRONG_PASSWORD = 0xC000006A",
        "kSecret = 0x1F2E3D4C",
        "TOKEN = 0x00ff00ff",
        "password: bytes32",
        "token: uint64_t",
        "x.password=md5hex",
        "password: SecretStr",
        "this.password=hashed",
        "  password: string",
        "connect(host, password=pw)",
        // Names of resources, files and mechanisms.
        "existingSecret: postgres-credentials-v2",
        "imagePullSecret: regcred-ghcr-2024",
        "secret: db-credentials-v2",
        "GOOGLE_APPLICATION_CREDENTIALS=config/gcp-key.json",
        "GOOGLE_APPLICATION_CREDENTIALS=service-account.json",
        "SSL_PRIVATE_KEY=certs/server.key",
        "JWT_PRIVATE_KEY=keys/jwt-private.pem",
        "SSH_PRIVATE_KEY=id_ed25519",
        "AWS_CREDENTIALS=default-profile",
        "ASK_PASSWORD=always",
        "SHOW_PASSWORD=hidden",
        "USE_SECRET=optional",
        r#"HEADER_AUTH="Authorization""#,
        r#"signing_key: "rsa-sha256""#,
        r#"auth: "scram-sha-256""#,
        r#"auth: "AWS4-HMAC-SHA256""#,
        r#"auth = "pkcs12-sha256""#,
        r#"apiKey = "X-%s-Key""#,
        r#"local argopts_pass="cCdHpPu""#,
        "first_pass: scan1024x",
        // Placeholders.
        "// https://me:pass@example.com/foo/bar?x=1&y=2#anchor",
        "const myURL = new URL('https://abc:xyz@example.com');",
        "// Prints https://abc:123@example.com/",
        "protocol://user:pass@host:port/uri?params#frag",
        "DATABASE_URL=postgres://USER:PASSWORD@HOST:PORT/DATABASE",
        "mongodb://username:password@host:27017/db",
        "DATABASE_URL=postgres://u:pw@h/db",
        "[![codecov](https://codecov.io/gh/time-rs/time/branch/main/graph/badge.svg?token=yt4XSmQNKQ)](https://codecov.io/gh/time-rs/time)",
        r#"OPENAI_API_KEY="your-api-key-goes-here""#,
        "API_KEY=your_api_key_here",
        "API_KEY=changeme",
        "OPENAI_API_KEY=sk-...",
        "OPENAI_API_KEY=sk-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        "Authorization: Bearer YOUR_TOKEN",
        "Authorization: Negotiate",
        "`Authorization: Basic base64(username:password)`",
        r#"headers = {"Authorization": f"Bearer {token}"}"#,
        r#"WWW-Authenticate: Bearer realm="example""#,
        "Use bearer authentication/authorization for the API",
        "Bearer tokens/credentials are opaque",
        // Captions, descriptions and shell expansions.
        r#""password": "Passwort","#,
        r#""password": "Password*""#,
        r#""forgot_password": "Forgot your password?","#,
        "imap.pass:'password git imap-send should use when logging in:password:->string'",
        r#"eval set -- "\${ZFTP_PWD:s!$1!$2!}""#,
        "dir=${DB_PASSWORD:-changeme}",
        "'[set the stow dir]:stow dir [$PWD]:_files -/'",
        r#""GET ../../../../etc/passwd HTTP/1.1\r\n" +"#,
        r#"if cookie := res.Cookies()[0]; cookie.Name != "flavor" {"#,
        "Cookie: theme=dark; lang=en",
        "Set-Cookie: flavor=chocolate; Path=/; Max-Age=3600; HttpOnly",
    ] {
        assert_untouched(text);
    }
}

#[test]
fn a_begin_line_without_key_material_is_a_mention_not_a_block() {
    assert_untouched(
        "  if (typeof pkcs8 !== 'string' || pkcs8.indexOf('-----BEGIN PRIVATE KEY-----') !== 0) {\n    throw new TypeError('\"pkcs8\" must be a PKCS#8 formatted string');\n  }\n",
    );
    assert_untouched(
        "const HEADER: &str = \"-----BEGIN OPENSSH PRIVATE KEY-----\";\nfn parse(input: &str) -> Result<Key, Error> {\n    todo!()\n}\n",
    );
    assert_untouched(
        r#"String pem = key.replace("-----BEGIN PRIVATE KEY-----", "").replaceAll("\\s", "").replace("-----END PRIVATE KEY-----", "");"#,
    );
    assert_untouched("-----BEGIN PRIVATE KEY----- is the PKCS#8 header");
    assert_untouched("-----BEGIN PRIVATE KEY-----\n-----END PRIVATE KEY-----\n");
    assert_untouched("-----BEGIN PRIVATE KEY-----\n...\n-----END PRIVATE KEY-----\n");
}

#[test]
fn a_key_block_ends_where_its_material_ends() {
    for (input, expected) in [
        (
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\nQyNTUxOQAAACB\n\nfn main() {}\n",
            "«REDACTED»\n\nfn main() {}\n",
        ),
        (
            "-----BEGIN DSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,0F0F\n\nMIIBuwIBAAKBgQD\n-----END DSA PRIVATE KEY-----\nafter",
            "«REDACTED»\nafter",
        ),
        (
            "-----BEGIN PRIVATE KEY-----\r\nMIIEvQIBADANBg\r\n-----END PRIVATE KEY-----\r\n",
            "«REDACTED»\r\n",
        ),
        (
            r#"  "private_key": "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg\nabcd\n-----END PRIVATE KEY-----\n","#,
            r#"  "private_key": "«REDACTED»\n","#,
        ),
        (
            "key: |\n  -----BEGIN RSA PRIVATE KEY-----\n  MIIEpAIBAAKCAQEA\n  -----END RSA PRIVATE KEY-----\nnext: 1\n",
            "key: |\n  «REDACTED»\nnext: 1\n",
        ),
        (
            "-----BEGIN PGP PRIVATE KEY BLOCK-----\n\nlQOYBGR\n=abcd\n-----END PGP PRIVATE KEY BLOCK-----",
            "«REDACTED»",
        ),
        (
            "---- BEGIN SSH2 ENCRYPTED PRIVATE KEY ----\nP2/56wAAA\n---- END SSH2 ENCRYPTED PRIVATE KEY ----",
            "«REDACTED»",
        ),
        (
            "Public-Lines: 1\nAAAAC3NzaC1lZDI1NTE5\nPrivate-Lines: 1\nAAAAIGJhc2U2NHByaXZhdGU\nPrivate-MAC: 00ff",
            "Public-Lines: 1\nAAAAC3NzaC1lZDI1NTE5\nPrivate-Lines: 1\n«REDACTED»\nPrivate-MAC: 00ff",
        ),
    ] {
        assert_eq!(redact(input), expected, "{input}");
    }
}

#[test]
fn values_under_secret_named_keys_are_masked_where_the_place_says_data() {
    let generated = "Kq7mN2pR9sT4vW6xY8zA1bC3dE5fG7hJ";
    for (input, expected) in [
        (format!("X-API-Key: {generated}"), "X-API-Key: «REDACTED»"),
        (
            format!("aws_secret_access_key = {generated}9kL2mN4p"),
            "aws_secret_access_key = «REDACTED»",
        ),
        (
            "api_key: Qz8mK2vL7pRt4WzNx9KmQ2vL".to_string(),
            "api_key: «REDACTED»",
        ),
        (
            "client_secret: Kq7mN2pR9sT4vW6xY8zA".to_string(),
            "client_secret: «REDACTED»",
        ),
        ("token: Xk9mQ2vL7pRt4WzN".to_string(), "token: «REDACTED»"),
        (
            "      POSTGRES_PASSWORD: Passw0rd123".to_string(),
            "      POSTGRES_PASSWORD: «REDACTED»",
        ),
        ("password: Summer2024".to_string(), "password: «REDACTED»"),
        // Configuration holds passwords of letters alone as well.
        (
            "password: CorrectHorseBatteryStaple".to_string(),
            "password: «REDACTED»",
        ),
        (
            "production:\n  adapter: postgresql\n  password: correcthorsebatterystaple\n"
                .to_string(),
            "production:\n  adapter: postgresql\n  password: «REDACTED»\n",
        ),
        (
            "spring.datasource.password=MusicalChair".to_string(),
            "spring.datasource.password=«REDACTED»",
        ),
        (
            "[db]\npassword=MusicalChair\r\n".to_string(),
            "[db]\npassword=«REDACTED»\r\n",
        ),
        (
            "Password: Xk9mQ2vL7pRt4WzN".to_string(),
            "Password: «REDACTED»",
        ),
        ("password: hunter2".to_string(), "password: «REDACTED»"),
        (
            "POSTGRES_PASSWORD: changeme".to_string(),
            "POSTGRES_PASSWORD: «REDACTED»",
        ),
        ("password=letmeinplease".to_string(), "password=«REDACTED»"),
        (
            r#""password": "correcthorsebatterystaple""#.to_string(),
            r#""password": "«REDACTED»""#,
        ),
        (
            r#""password": "my secret pass 99""#.to_string(),
            r#""password": "«REDACTED»""#,
        ),
        (
            r#"BORG_PASSPHRASE="correct horse battery staple""#.to_string(),
            r#"BORG_PASSPHRASE="«REDACTED»""#,
        ),
        (
            "SSH_KEY_PASSPHRASE=correct horse battery staple".to_string(),
            "SSH_KEY_PASSPHRASE=«REDACTED»",
        ),
        (
            "PGPASSWORD=S3cretPw9 psql -h db -U app".to_string(),
            "PGPASSWORD=«REDACTED» psql -h db -U app",
        ),
    ] {
        assert_eq!(redact(&input), expected, "{input}");
    }
}

#[test]
fn secret_named_keys_are_recognised_in_every_spelling() {
    let value = "x9KmQ2vL7pRt4WzN";
    for key in [
        "PGPASSWORD",
        "MYSQL_PWD",
        "DB_PASS",
        "REDIS_PASS",
        "SMTP_PASS",
        "SECRET_KEY_BASE",
        "APP_KEY",
        "RAILS_MASTER_KEY",
        "MASTER_KEY",
        "OPENAI_KEY",
        "STRIPE_KEY",
        "SESSION_KEY",
        "HMAC_KEY",
        "AZURE_STORAGE_KEY",
        "ACCOUNT_KEY",
        "MYSQLPASSWORD",
        "DBPASSWORD",
        "AUTHTOKEN",
        "CLIENTSECRET",
        "ENCRYPTION_KEY",
        "JWT_SIGNING_KEY",
        "pwd",
    ] {
        assert!(is_secret_name(key), "{key}");
        assert_eq!(
            redact(&format!("{key}={value}")),
            format!("{key}=«REDACTED»")
        );
    }
    for (input, expected) in [
        (format!("authtoken: {value}"), "authtoken: «REDACTED»"),
        (format!("pass: {value}"), "pass: «REDACTED»"),
        (
            format!("secret_key_base: {value}"),
            "secret_key_base: «REDACTED»",
        ),
        (
            format!("Server=db;Uid=app;Pwd={value};"),
            "Server=db;Uid=app;Pwd=«REDACTED»;",
        ),
        (
            // Split so that secret scanners do not take the fixture for a key.
            concat!(
                "AccountName=acct;AccountKey=a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8s9T0",
                "u1V2w3X4y5Z6a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7==;EndpointSuffix=core.windows.net"
            )
            .to_string(),
            "AccountName=acct;AccountKey=«REDACTED»;EndpointSuffix=core.windows.net",
        ),
    ] {
        assert_eq!(redact(&input), expected, "{input}");
    }
    for name in [
        "HASPAUTH",
        "OAUTH",
        "XAUTHORITY",
        "SSH_AUTH_SOCK",
        "GIT_AUTHOR_NAME",
        "OAUTH_CLIENT_ID",
        "MAX_TOKENS",
        "max_tokens",
        "token_type",
        "PASSWORD_FILE",
        "PUBLIC_KEY",
        "PRIMARY_KEY",
        "sort_key",
        "next_token",
        "SHOW_PASSWORD",
        "database",
        "keyboard",
    ] {
        assert!(!is_secret_name(name), "{name}");
    }
}

#[test]
fn every_authorization_scheme_and_session_cookies_are_masked() {
    for (input, expected) in [
        (
            "Authorization: SSWS 00a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8s9T0",
            "Authorization: SSWS «REDACTED»",
        ),
        (
            "Authorization: Key a1B2c3D4e5F6g7H8i9J0k1L2",
            "Authorization: Key «REDACTED»",
        ),
        (
            "Authorization: PRIVATE-TOKEN zm9VYmFyYmF6cXV4MTIzNDU2Nzg5MA",
            "Authorization: PRIVATE-TOKEN «REDACTED»",
        ),
        (
            "Authorization: Zm9vYmFyYmF6cXV4MTIzNDU2Nzg5MA",
            "Authorization: «REDACTED»",
        ),
        (
            "Proxy-Authorization: Custom a1B2c3D4e5F6g7H8",
            "Proxy-Authorization: Custom «REDACTED»",
        ),
        (
            "Cookie: session=a1b2c3d4e5f6a7b8c9d0e1f2; theme=dark",
            "Cookie: session=«REDACTED»; theme=dark",
        ),
        (
            "Set-Cookie: session=zm9VYmFyYmF6cXV4MTIzNDU2Nzg5MA; HttpOnly",
            "Set-Cookie: session=«REDACTED»; HttpOnly",
        ),
    ] {
        assert_eq!(redact(input), expected, "{input}");
    }
    let discord = token(&[
        "Authorization: Bot ",
        "MTIzNDU2Nzg5MDEyMzQ1Njc4",
        ".GaBcDe.",
        "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8s9",
    ]);
    assert_eq!(redact(&discord), "Authorization: Bot «REDACTED»");
}

#[test]
fn url_credentials_are_masked_in_every_position() {
    for (input, expected) in [
        (
            "redis://:hunter2pass@cache.internal:6379/0",
            "redis://:«REDACTED»@cache.internal:6379/0",
        ),
        (
            "REDIS_URL=redis://:hunter2pass@localhost:6379",
            "REDIS_URL=redis://:«REDACTED»@localhost:6379",
        ),
        (
            "postgres://app:p@ssw0rd!23@db.internal:5432/prod",
            "postgres://app:«REDACTED»@db.internal:5432/prod",
        ),
        (
            "https://a1B2c3D4e5F6g7H8i9J0@dev.azure.com/org/project/_git/repo",
            "https://«REDACTED»@dev.azure.com/org/project/_git/repo",
        ),
        (
            "https://a1B2c3D4e5F6g7H8i9J0:x-oauth-basic@github.com/o/r.git",
            "https://«REDACTED»:«REDACTED»@github.com/o/r.git",
        ),
        (
            "https://api.example.com/v1/x?key=a1B2c3D4e5F6g7H8i9J0",
            "https://api.example.com/v1/x?key=«REDACTED»",
        ),
        (
            "https://api.example.com/v1/x?sig=a1B2c3D4e5F6g7H8i9J0&v=2",
            "https://api.example.com/v1/x?sig=«REDACTED»&v=2",
        ),
        (
            "https://app.example.com/cb?code=a1B2c3D4e5F6g7H8i9J0#done",
            "https://app.example.com/cb?code=«REDACTED»#done",
        ),
        (
            "https://b.s3.amazonaws.com/o?X-Amz-Date=20240101T000000Z&X-Amz-Signature=fe5f80f77d5fa3beca038a248ff027d0445342fe2855ddc963176630326f1024",
            "https://b.s3.amazonaws.com/o?X-Amz-Date=20240101T000000Z&X-Amz-Signature=«REDACTED»",
        ),
        (
            // Split so that secret scanners do not take the fixture for a hook.
            concat!(
                "https://hooks.slack.com/services/",
                "T01234567/B01234567/a1B2c3D4e5F6g7H8i9J0k1L2"
            ),
            "https://hooks.slack.com/services/T01234567/B01234567/«REDACTED»",
        ),
        (
            "https://api.telegram.org/bot123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw/getMe",
            "https://api.telegram.org/bot«REDACTED»/getMe",
        ),
        (
            "curl -u admin:S3cretPw9 https://host/api",
            "curl -u admin:«REDACTED» https://host/api",
        ),
        (
            "?access_token=kjfch2345sdf#frag",
            "?access_token=«REDACTED»#frag",
        ),
    ] {
        assert_eq!(redact(input), expected, "{input}");
    }
}

#[test]
fn a_url_on_its_own_loses_password_and_secret_parameters_whatever_they_look_like() {
    let redactor = Redactor::new();
    for (input, expected) in [
        (
            "https://user:wordlikepassword@gateway.example/v1",
            "https://user:«REDACTED»@gateway.example/v1",
        ),
        (
            "wss://host.example/realtime?api-key=wordlikekey&api-version=2025-04-01",
            "wss://host.example/realtime?api-key=«REDACTED»&api-version=2025-04-01",
        ),
        ("https://api.openai.com/v1", "https://api.openai.com/v1"),
    ] {
        assert_eq!(redactor.redact_url(input), expected);
    }
}

#[test]
fn passwords_are_masked_in_the_other_ways_of_writing_an_assignment() {
    for (input, expected) in [
        (
            r#"password := "x9KmQ2vL7pRt4WzN""#,
            r#"password := "«REDACTED»""#,
        ),
        (
            "define('DB_PASSWORD', 'x9KmQ2vL7pRt4WzN');",
            "define('DB_PASSWORD', '«REDACTED»');",
        ),
        (
            "password => 'x9KmQ2vL7pRt4WzN',",
            "password => '«REDACTED»',",
        ),
        (
            r#"os.environ["API_KEY"] = "x9KmQ2vL7pRt4WzN""#,
            r#"os.environ["API_KEY"] = "«REDACTED»""#,
        ),
        (
            "<password>x9KmQ2vL7pRt4WzN</password>",
            "<password>«REDACTED»</password>",
        ),
        (
            r#"<add key="ApiKey" value="x9KmQ2vL7pRt4WzN" />"#,
            r#"<add key="ApiKey" value="«REDACTED»" />"#,
        ),
        (
            "mysql -u root -pS3cretPw9 db",
            "mysql -u root -p«REDACTED» db",
        ),
        (
            "sshpass -p S3cretPw9 ssh root@host",
            "sshpass -p «REDACTED» ssh root@host",
        ),
        (
            "docker login -u me --password S3cretPw9",
            "docker login -u me --password «REDACTED»",
        ),
        (
            "docker login -u me -p S3cretPw9 registry.example",
            "docker login -u me -p «REDACTED» registry.example",
        ),
        ("--token x9KmQ2vL7pRt4WzN", "--token «REDACTED»"),
        (
            "machine github.com login me password x9KmQ2vL7pRt4WzN",
            "machine github.com login me password «REDACTED»",
        ),
        ("requirepass x9KmQ2vL7pRt4WzN", "requirepass «REDACTED»"),
    ] {
        assert_eq!(redact(input), expected, "{input}");
    }
    for text in [
        "mkdir -p build/out",
        "ssh -p 2222 host",
        "docker run -p 8080:80 image",
        "gh auth login --with-token < token.txt",
        "docker login --password-stdin",
        "<name>password</name>",
        "token := parser.Next()",
    ] {
        assert_untouched(text);
    }
}

#[test]
fn no_rule_reaches_across_a_line_end() {
    for text in [
        "\t// Authorization: Bearer\n\tregexp.MustCompile(`eyJ`)",
        "EMPTY_TOKEN=\nNEXT_LINE_VALUE_123\nmore",
        "api_key:\nmodel9000x\n",
        "password:\n  hunter22\n",
        "Cookie:\nsession=a1b2c3d4e5f6a7b8c9d0e1f2",
    ] {
        assert_untouched(text);
    }
}

#[test]
fn a_dummy_key_is_not_cut_out_of_every_sentence() {
    for (dummy, text) in [
        (
            "lm-studio",
            "Start lm-studio, then curl http://lm-studio:1234/v1",
        ),
        ("anything", "Is there anything else?"),
        ("password", r#"if password == "" {"#),
        ("not-needed", "a key is not-needed here"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            format!("api_key: {dummy}\napi_base_url: http://localhost:1234/v1\n"),
        )
        .unwrap();
        let env = MapEnv::new();
        let settings = Settings::load(&Paths::at(dir.path()), &env, &Overrides::default()).unwrap();
        let redactor = Redactor::for_session(&env, &settings);
        assert_eq!(redactor.redact(text), text, "{dummy}");
    }
}

#[test]
fn quoted_keys_header_schemes_and_url_passwords_are_masked() {
    for (input, expected) in [
        (r#""api_key": "abcdef123456""#, r#""api_key": "«REDACTED»""#),
        (
            r#"{'client_secret': 'a1b2c3d4e5'}"#,
            r#"{'client_secret': '«REDACTED»'}"#,
        ),
        (
            "Authorization: Basic dXNlcjpwYXNzd29yZA==",
            "Authorization: Basic «REDACTED»",
        ),
        (
            r#"-H "authorization: token 0123456789abcdef""#,
            r#"-H "authorization: token «REDACTED»""#,
        ),
        (
            "Authorization: abcdef0123456789",
            "Authorization: «REDACTED»",
        ),
        ("x-api-key: abcdef0123456789", "x-api-key: «REDACTED»"),
        ("apikey=abcdef0123456789", "apikey=«REDACTED»"),
        (
            "https://user:hunter2pass@host/db",
            "https://user:«REDACTED»@host/db",
        ),
        (
            "DATABASE_URL=postgres://u:pw99@h/db",
            "DATABASE_URL=postgres://u:«REDACTED»@h/db",
        ),
        (
            "curl 'https://api.example/v1?api_key=abcdef0123456789&x=1'",
            "curl 'https://api.example/v1?api_key=«REDACTED»&x=1'",
        ),
        (
            "mysql --password=S3cretPw db",
            "mysql --password=«REDACTED» db",
        ),
        ("password: hunter22", "password: «REDACTED»"),
        (
            r#""authorization": "Bearer AAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81""#,
            r#""authorization": "Bearer «REDACTED»""#,
        ),
        (
            r#"default_secret = "epo20pdosl;dksldkmm""#,
            r#"default_secret = "«REDACTED»""#,
        ),
        ("passwd='geheim$parole')", "passwd='«REDACTED»')"),
        (r#"DB_PASSWORD="swordfish""#, r#"DB_PASSWORD="«REDACTED»""#),
        ("api_key: abc123def456ghi7", "api_key: «REDACTED»"),
        (
            r#""auth": "dXNlcjpwYXNzd29yZA==""#,
            r#""auth": "«REDACTED»""#,
        ),
        ("_auth=dXNlcjpwYXNzd29yZDE=", "_auth=«REDACTED»"),
        (
            "clientSecret: 'CZuvCL49d9OwfGsR'",
            "clientSecret: '«REDACTED»'",
        ),
        // Inside a string literal of source code the escape that follows
        // the value is not part of it.
        (
            r#"let yaml = "api_key: abc123def456ghi7\nmodel: m\n";"#,
            r#"let yaml = "api_key: «REDACTED»\nmodel: m\n";"#,
        ),
        (
            "got Bearer abcdefghijklmnop0123456789 back",
            "got Bearer «REDACTED» back",
        ),
    ] {
        assert_eq!(redact(input), expected, "{input}");
    }
}

#[test]
fn an_env_file_keeps_its_keys_and_loses_its_values() {
    let input = "\
# local settings
APP_NAME=demo
PORT=8080
DB_PASSWORD=swordfish
export API_TOKEN=abcd1234efgh
SESSION_SECRET='keyboard cat walks'
STRIPE_SECRET_KEY=\"whsec_abcdefghijklmnop\"
AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY
EMPTY_TOKEN=
";
    let expected = "\
# local settings
APP_NAME=demo
PORT=8080
DB_PASSWORD=«REDACTED»
export API_TOKEN=«REDACTED»
SESSION_SECRET='«REDACTED»'
STRIPE_SECRET_KEY=\"«REDACTED»\"
AWS_SECRET_ACCESS_KEY=«REDACTED»
EMPTY_TOKEN=
";
    assert_eq!(redact(input), expected);
}

#[test]
fn real_credential_formats_are_masked_whole() {
    let b62 = "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8";
    let samples = [
        token(&["sk-", "proj-", b62, b62, "_-", b62]),
        token(&["sk-", "ant-api03-", b62, "-", b62, "AA"]),
        token(&[
            "sk-",
            "or-v1-",
            "0123456789abcdef0123456789abcdef0123456789abcdef",
        ]),
        token(&["AIza", "SyD-", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P"]),
        token(&["ya29", ".", "a0AfH6SMBx-", b62]),
        token(&["ghp", "_", b62]),
        token(&["gho", "_", b62]),
        token(&["github", "_pat_", "11ABCDEFG0", b62, "_", b62]),
        token(&["glpat", "-", "a1B2c3D4e5F6g7H8i9J0"]),
        token(&[
            "xoxb",
            "-",
            "123456789012",
            "-",
            "1234567890123",
            "-",
            "a1B2c3D4e5F6g7H8i9J0k1L2",
        ]),
        token(&[
            "xapp",
            "-1-",
            "A0123456789",
            "-",
            "1234567890123",
            "-",
            "abcdef0123456789",
        ]),
        token(&["AKIA", "IOSFODNN7EXAMPLE"]),
        token(&["ASIA", "IOSFODNN7EXAMPLE"]),
        token(&["sk", "_live_", "a1B2c3D4e5F6g7H8i9J0k1L2"]),
        token(&["rk", "_test_", "a1B2c3D4e5F6g7H8i9J0k1L2"]),
        token(&["npm", "_", b62]),
        token(&["hf", "_", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7"]),
        token(&[
            "SG",
            ".",
            "a1B2c3D4e5F6g7H8i9J0k1",
            ".",
            "L2m3N4o5P6q7R8s9T0u1V2w3X4y5Z6a7B8c9D0e1F2g",
        ]),
        token(&["xai", "-", b62, "a1B2c3D4"]),
        token(&["gsk", "_", b62, "a1B2c3D4e5F6"]),
        token(&["GOCSPX", "-", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4"]),
        token(&["1//", "0gLx", b62, "-", b62]),
        token(&["whsec", "_", b62]),
        token(&[
            "dop",
            "_v1_",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ]),
        token(&["pypi", "-AgE", "IcHlwaS5vcmcCJDAxMjM0NTY3ODkwYWJjZGVm"]),
        token(&["dckr", "_pat_", "a1B2c3D4e5F6g7H8i9J0k1L2m3N"]),
        token(&["sbp", "_", "0123456789abcdef0123456789abcdef01234567"]),
        token(&["r8", "_", b62, "a1B2"]),
        token(&[
            "tskey",
            "-auth-",
            "kAbCdE1CNTRL",
            "-",
            "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6",
        ]),
        token(&["shpat", "_", "0123456789abcdef0123456789abcdef"]),
        token(&[
            "sntrys",
            "_",
            "eyJpYXQiOjE3MDAwMDAwMDAuMCwidXJsIjoiaHR0cHM6Ly9zZW50cnkuaW8ifQ",
        ]),
        token(&[
            "AGE-SECRET-KEY-",
            "1",
            "QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ",
        ]),
        token(&[
            "MTIzNDU2Nzg5MDEyMzQ1Njc4",
            ".GaBcDe.",
            "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8s9",
        ]),
        token(&[
            "eyJhbGciOiJSU0EtT0FFUCJ9",
            ".",
            "OKOawDo13gRp2ojaHV7LFpZcgV7T6DVZKTyKOMTYUmKoTCVJRgckCL9kiMT03JGe",
            ".",
            "48V1_ALb6US04U3b",
            ".",
            "5eym8TW_c8SuK0ltJ3rpYIzOeDQz7TALvtu6UG9oMo4vpzs9tX_EFShS8iB7j6ji",
            ".",
            "XFBoMYUZodetZdvTiFvSkQ",
        ]),
    ];
    for sample in &samples {
        for text in [
            sample.clone(),
            format!("found {sample} in the log"),
            format!("KEY=\"{sample}\""),
            format!("url: https://host/path/{sample}?x=1"),
        ] {
            let out = redact(&text);
            assert!(
                !out.contains(sample.as_str()),
                "{sample} survived in {out:?}"
            );
            assert!(contains_mask(&out));
        }
    }
}

#[test]
fn a_private_key_without_its_end_line_is_masked_to_the_end() {
    let out = redact(
        "$ head -3 id_ed25519\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\nQyNTUxOQAAACB",
    );
    assert_eq!(out, "$ head -3 id_ed25519\n«REDACTED»");

    let two = redact(
        "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\nbetween\n-----BEGIN EC PRIVATE KEY-----\nBBBB\n-----END EC PRIVATE KEY-----\nafter",
    );
    assert_eq!(two, "«REDACTED»\nbetween\n«REDACTED»\nafter");
    assert_untouched("-----BEGIN PUBLIC KEY-----\nMIIB\n-----END PUBLIC KEY-----");
}

#[test]
fn redaction_is_idempotent() {
    let input = "\
OPENAI_API_KEY=sk-abcdefghij1234567890ABCD
Authorization: Bearer abcdef123456.ghijkl
\"api_key\": \"abcdef123456\"
https://user:hunter2pass@host/db
-----BEGIN RSA PRIVATE KEY-----
MIIE";
    let once = redact(input);
    assert_eq!(redact(&once), once);
    assert_eq!(once.matches(MASK).count(), 5);
}

#[test]
fn known_values_are_masked_wherever_they_appear() {
    let redactor =
        Redactor::new().with_secrets(["correct-horse", "correct-horse-battery", "short"]);
    assert_eq!(
        redactor.redact("a correct-horse-battery and a correct-horse; short stays"),
        "a «REDACTED» and a «REDACTED»; short stays"
    );
    assert_eq!(format!("{redactor:?}"), "Redactor { known_secrets: 2 }");
}

#[test]
fn a_session_knows_configured_and_environment_secrets() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.yaml"),
        "api_key: configured-openai-key\nmcp_servers:\n  gh:\n    command: npx\n    env:\n      GITHUB_TOKEN: mcp-server-credential\n      LOG_LEVEL: verbose-logging\n",
    )
    .unwrap();
    let env = MapEnv::new()
        .with("NPM_TOKEN", "npm-registry-credential")
        .with("ANTHROPIC_AUTH_TOKEN", "bearer-from-environment")
        // Names that merely contain a secret word, and values that are not
        // credentials, are left alone.
        .with("GIT_AUTHOR_NAME", "Jane Doe Longname")
        .with("SSH_AUTH_SOCK", "/tmp/ssh-agent.socket")
        .with("XAUTHORITY", "/home/jane/.Xauthority")
        .with("OAUTH_CLIENT_ID", "public-client-identifier")
        .with("CI_JOB_TOKEN", "true")
        .with("KUBE_TOKEN", "/var/run/secrets/token");
    let settings = Settings::load(&Paths::at(dir.path()), &env, &Overrides::default()).unwrap();
    let redactor = Redactor::for_session(&env, &settings);

    let text = "configured-openai-key mcp-server-credential npm-registry-credential bearer-from-environment";
    assert_eq!(
        redactor.redact(text),
        "«REDACTED» «REDACTED» «REDACTED» «REDACTED»"
    );

    let kept = "Jane Doe Longname /tmp/ssh-agent.socket /home/jane/.Xauthority public-client-identifier verbose-logging /var/run/secrets/token true";
    assert_eq!(redactor.redact(kept), kept);
}

#[test]
fn the_mask_checks_guard_file_writes() {
    assert!(!contains_mask("plain"));
    assert!(contains_mask("key = «REDACTED»"));

    assert!(adds_mask("key = real-secret", "key = «REDACTED»"));
    assert!(adds_mask("a «REDACTED»", "a «REDACTED» b «REDACTED»"));
    // A file that already documents the mask may keep it.
    assert!(!adds_mask("mask is «REDACTED»", "the mask is «REDACTED»"));
    assert!(!adds_mask("«REDACTED» «REDACTED»", "«REDACTED»"));
    assert!(!adds_mask("plain", "still plain"));
}

#[test]
fn text_with_the_mask_already_in_it_is_left_alone() {
    assert_untouched("API_KEY=«REDACTED»");
    assert_untouched("Authorization: Bearer «REDACTED»");
    assert_untouched("https://user:«REDACTED»@host/db");
}
