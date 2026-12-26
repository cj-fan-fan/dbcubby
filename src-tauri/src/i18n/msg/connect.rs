//! Texts of `connect`.

msgs! {
    CONNECT_ASK_ADMINISTRATOR_ALLOW_PG_HBA: "请管理员在 pg_hba.conf 里放行；如果要求 SSL（hostssl），把 SSL 模式改成 require 以上。", "Ask the administrator to allow it in pg_hba.conf; if SSL is required (hostssl), set the SSL mode to require or higher.";
    CONNECT_CANT_REACH_HOST_PORT_WHAT: "连不上 {host}:{port}：{what}", "Can’t reach {host}:{port}: {what}";
    CONNECT_CHECK_USER_NAME_PASSWORD_AUTH: "检查「常规」里的用户名、密码和认证库（authSource，通常是 admin）。", "Check the user name, password and auth database (authSource, usually admin) under General.";
    CONNECT_CHECK_USER_NAME_PASSWORD_UNDER: "检查「常规」里的用户名和密码；如果这个用户要求客户端证书（REQUIRE X509），在 SSL 标签选择证书和私钥。", "Check the user name and password under General; if this user requires a client certificate (REQUIRE X509), choose a certificate and private key on the SSL tab.";
    CONNECT_CHECK_USER_NAME_PASSWORD_UNDER_GENERAL: "检查「常规」里的用户名和密码。", "Check the user name and password under General.";
    CONNECT_CHOOSE_CLIENT_CERTIFICATE_PRIVATE_KEY: "在 SSL 标签选择客户端证书和私钥。", "Choose a client certificate and private key on the SSL tab.";
    CONNECT_CHOOSE_PRIVATE_KEY_FILE_WHAT: "请为{what}选择私钥文件", "Choose a private key file for {what}";
    CONNECT_CONNECTING_HOST_PORT_TIMED_OUT: "连接 {host}:{port} 超时（{timeout} 秒）", "Connecting to {host}:{port} timed out ({timeout} s)";
    CONNECT_CONNECTION_DOESNT_USE_SSH_TUNNEL: "这个连接没有开启 SSH 隧道", "This connection doesn’t use an SSH tunnel";
    CONNECT_CONNECTION_REFUSED_WRONG_PORT_DATABASE: "连接被拒绝（端口不对，或数据库没有运行）", "Connection refused (wrong port, or the database isn’t running)";
    CONNECT_DATABASE_AUTHENTICATION: "数据库认证", "Database authentication";
    CONNECT_DATABASE_AUTHENTICATION_FAILED_WRONG_USER: "数据库认证失败：用户名、密码或认证库不对", "Database authentication failed: wrong user name, password or auth database";
    CONNECT_DATABASE_CONNECTION_PARAMS: "数据库连接 {params}", "Database connection {params}";
    CONNECT_DATABASE_CONNECTION_TARGET: "数据库连接 {target}", "Database connection {target}";
    CONNECT_DATABASE_DOESNT_EXIST: "数据库不存在", "The database doesn’t exist";
    CONNECT_ENTER_HOST_WHAT: "请填写{what}的主机", "Enter the host of {what}";
    CONNECT_ENTER_PASSWORD_UNDER_GENERAL: "在「常规」里填写密码。", "Enter the password under General.";
    CONNECT_HOST_NAME_NOT_FOUND_DNS: "找不到这个主机名（DNS 解析失败）", "Host name not found (DNS lookup failed)";
    CONNECT_H_P_VIA_SSH_TUNNEL: "{h}:{p}（经 SSH 隧道）", "{h}:{p} (via SSH tunnel)";
    CONNECT_INCLUDING_TLS_HANDSHAKE: "含 TLS 握手", "including TLS handshake";
    CONNECT_JUMP_HOST_NUMBER: "跳板机 {number}", "jump host {number}";
    CONNECT_NOT_REDIS_CLUSTER_SENTINEL_CONNECTION: "不是 Redis 集群 / 哨兵连接", "Not a Redis Cluster / Sentinel connection";
    CONNECT_OPEN_DATABASE_FILE: "打开数据库文件", "Open database file";
    CONNECT_SERVER_DOESNT_ACCEPT_CERTIFICATE_CN: "服务器不接受这张证书：证书的 CN 要和用户名一致，并由服务器信任的 CA 签发。", "The server doesn’t accept this certificate: its CN must match the user name and it must be signed by a CA the server trusts.";
    CONNECT_SERVER_DOESNT_ALLOW_USER_CONNECT: "服务器不允许这个用户从这里连接（pg_hba.conf）", "The server doesn’t allow this user to connect from here (pg_hba.conf)";
    CONNECT_SERVER_REQUIRES_CLIENT_CERTIFICATE_USER: "服务器要求客户端证书（这个用户用证书登录）", "The server requires a client certificate (this user logs in with a certificate)";
    CONNECT_SERVER_REQUIRES_ENCRYPTED_CONNECTION: "服务器要求加密连接", "The server requires an encrypted connection";
    CONNECT_SERVER_REQUIRES_PASSWORD: "服务器要求密码", "The server requires a password";
    CONNECT_SET_MODE_REQUIRED_HIGHER_SSL: "在 SSL 标签把模式改成 REQUIRED 或以上。", "Set the mode to REQUIRED or higher on the SSL tab.";
    CONNECT_SSH_AUTHENTICATION: "SSH 认证", "SSH authentication";
    CONNECT_SSH_CONNECTION: "SSH 连接", "SSH connection";
    CONNECT_SSH_SERVER: "SSH 服务器", "SSH server";
    CONNECT_TUNNEL: "隧道", "Tunnel";
    CONNECT_VIA_SSH_TUNNEL: "（经 SSH 隧道）", " (via SSH tunnel)";
    CONNECT_WRONG_DATABASE_PASSWORD: "数据库密码错误", "Wrong database password";
    CONNECT_WRONG_DATABASE_PASSWORD_WRONG_ACL: "数据库密码错误（或 ACL 用户名不对）", "Wrong database password (or wrong ACL user name)";
    CONNECT_WRONG_DATABASE_USER_NAME_PASSWORD: "数据库用户名或密码错误", "Wrong database user name or password";
}
