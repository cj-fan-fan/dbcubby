//! Texts of `find` (1.17.0: find a value in the whole database).

msgs! {
    FIND_EMPTY_VALUE: "要找的值是空的", "The value to find is empty";
    FIND_VALUE_TOO_LONG: "要找的值太长了，最多 1000 个字", "The value to find is too long: 1,000 characters at most";
    FIND_NO_KINDS: "至少勾一种列的类型", "Tick at least one column type";
    FIND_NO_DATABASE: "先选一个库", "Choose a database first";
    FIND_REDIS_NOT_A_NUMBER: "Redis 的库是数字，没有 {db} 这个库", "A Redis database is a number: there’s no database {db}";
    FIND_COMMAND_NOT_ALLOWED: "查找不发这个命令：{command}", "Find doesn’t send this command: {command}";
    FIND_FAILED: "查找出错了", "The search failed";
}
