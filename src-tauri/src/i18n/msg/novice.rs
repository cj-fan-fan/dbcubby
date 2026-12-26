//! Texts of `novice` (1.15.0: 新手界面).

msgs! {
    NOVICE_RULE_BAD_DIVISOR: "金额的倍数只能是 1、10、100、1000 或 10000", "The amount divisor must be 1, 10, 100, 1000 or 10000";
    NOVICE_RULE_BAD_SYMBOL: "货币符号最多 8 个字符，不能有控制字符", "The currency symbol can have at most 8 characters and no control characters";
    NOVICE_RULE_BAD_CURRENCY: "币种要写成三个大写字母的代码，比如 CNY、USD", "The currency must be a three-letter code in capitals, such as CNY or USD";
    NOVICE_RULE_UNKNOWN: "这一版不认识这种显示规则", "This version doesn’t know this display rule";
    NOVICE_DISPLAY_FILE_UNREADABLE: "显示规则的文件读不了（可能是更新版本写的），这一版不改它", "The display rules file can’t be read (it may be from a newer version), so this version leaves it as it is";
    NOVICE_DISPLAY_TOO_LONG: "名字太长或规则太多", "A name is too long or there are too many rules";
    NOVICE_TABLE_NOT_FOUND: "找不到这张表", "Couldn’t find this table";
    NOVICE_LOOKUP_TIMED_OUT: "查名字超时了", "Looking up the names timed out";
    NOVICE_LABEL_MISSING: "这张表没有这一列", "This table has no such column";
    NOVICE_LABEL_NOT_TEXT: "只能用文字类型的列当名字", "Only a text column can be used as the name";
    NOVICE_LABEL_SENSITIVE: "这一列是敏感信息（密码、token、手机号这类），不能拿来当名字显示", "This column holds sensitive data (passwords, tokens, phone numbers and the like), so it can’t be shown as a name";
    NOVICE_LABEL_IS_KEY: "主键本身不能当名字", "The primary key itself can’t be the name";
    NOVICE_SAMPLE_FAILED: "示例库没建成，可以再试一次", "The sample database couldn’t be created. You can try again";
    NOVICE_SAMPLE_CONNECTION_NAME: "示例库", "Sample Database";
    NOVICE_SAMPLE_CUSTOMERS: "顾客：每行是一位在网店买过东西的人。", "Customers: each row is a person who bought something from the shop.";
    NOVICE_SAMPLE_CUSTOMER_NAME: "顾客的名字", "The customer’s name";
    NOVICE_SAMPLE_ORDERS: "订单：每行是一次下单，customer_id 指向下单的顾客。", "Orders: each row is one order; customer_id points at the customer who placed it.";
    NOVICE_SAMPLE_ORDER_CUSTOMER: "下单人", "Who placed the order";
    NOVICE_SAMPLE_ORDER_STATUS: "订单状态", "Order status";
    NOVICE_SAMPLE_ORDER_TOTAL: "订单总额", "Order total";
    NOVICE_SAMPLE_YUAN: "元", "dollars";
    NOVICE_SAMPLE_PENDING: "待付款", "Awaiting payment";
    NOVICE_SAMPLE_PAID: "已付款", "Paid";
    NOVICE_SAMPLE_SHIPPED: "已发货", "Shipped";
    NOVICE_SAMPLE_CANCELLED: "已取消", "Cancelled";
    NOVICE_SAMPLE_PAYMENTS: "付款记录：每个订单一行，amount_cents 以分为单位，paid_at 是付款时间（Unix 秒）。", "Payments: one row per order; amount_cents is in cents and paid_at is when it was paid (Unix seconds).";
    NOVICE_SAMPLE_PAYMENT_STATUS: "付款状态", "Payment status";
    NOVICE_SAMPLE_PAY_PENDING: "未付款", "Unpaid";
    NOVICE_SAMPLE_REFUNDED: "已退款", "Refunded";
    NOVICE_SAMPLE_FAILED_PAY: "付款失败", "Payment failed";
    NOVICE_SAMPLE_AMOUNT: "付款金额", "Amount paid";
    NOVICE_SAMPLE_CENTS: "分", "cents";
    NOVICE_SAMPLE_PAID_AT: "付款时间", "When it was paid";
    NOVICE_SAMPLE_UNIX_SECONDS: "Unix 秒", "Unix seconds";
}
