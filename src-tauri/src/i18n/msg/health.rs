//! Texts of `health` (1.13.0: the database health check).

msgs! {
    HEALTH_BAD_CONNECTION_ID: "连接编号不对", "Invalid connection ID";
    HEALTH_FILE_FROM_NEWER_VERSION: "体检结果是更新版本的 DBCubby 写的，这一版不改它", "The health check results were written by a newer DBCubby; this version leaves them as they are";
    HEALTH_COMMAND_NOT_ALLOWED: "体检不发这个命令：{command}", "The health check doesn’t send this command: {command}";
    HEALTH_COMMAND_TIMED_OUT: "命令 3 秒内没有返回", "The command didn’t return within 3 seconds";
    HEALTH_ALREADY_RUNNING: "这个连接正在体检", "A health check of this connection is already running";
    HEALTH_NO_DATABASE: "这个连接没有可以体检的库", "This connection has no database to check";
    HEALTH_FIX_NOT_AVAILABLE: "这一条没有可以直接执行的修复语句", "This finding has no fix statement to run";
    HEALTH_NO_STATEMENT_TIME_LIMIT: "服务器不接受每条语句的时间上限（{why}）。为了不让体检的语句没有上限地跑下去，这一轮没有查", "The server didn’t accept a time limit for each statement ({why}). So that no check runs without one, nothing was checked this time";
}
