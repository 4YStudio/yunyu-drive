use serde::{Serialize, Serializer};

/// A flat error type that serialises to a plain string for the frontend.
#[derive(Debug, Clone)]
pub struct AppError(pub String);

impl AppError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AppError {}

impl Serialize for AppError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl From<libquarkpan::QuarkPanError> for AppError {
    fn from(value: libquarkpan::QuarkPanError) -> Self {
        Self(describe(&value))
    }
}

impl From<std::io::Error> for AppError {
    fn from(value: std::io::Error) -> Self {
        Self(io_message(&value, None))
    }
}

/// What a local file error means, in words someone can act on.
///
/// A raw `输入/输出错误 (os error 5)` points at the network drive when the
/// real problem is the local one — a folder on a stick that was pulled out, a
/// file renamed mid-transfer. Naming the cause costs nothing and saves a
/// support round trip.
pub fn io_message(err: &std::io::Error, path: Option<&std::path::Path>) -> String {
    let what = match (err.kind(), err.raw_os_error()) {
        (std::io::ErrorKind::NotFound, _) => "找不到这个文件（可能已被移动或删除）",
        (std::io::ErrorKind::PermissionDenied, _) => "没有访问权限",
        (_, Some(5)) => "读取失败（输入/输出错误），文件可能已被移动、所在磁盘已卸载或介质异常",
        (_, Some(28)) => "磁盘空间不足",
        (std::io::ErrorKind::AlreadyExists, _) => "同名文件已存在",
        (std::io::ErrorKind::IsADirectory, _) => "这是一个文件夹，不是文件",
        (_, _) if err.to_string().contains("Is a directory") => "这是一个文件夹，不是文件",
        (_, _) => "文件读写失败",
    };
    match path {
        Some(path) => format!("{what}：{}（{err}）", path.display()),
        None => format!("{what}：{err}"),
    }
}

/// True when the drive is telling us the session is gone.
///
/// These used to be retried like any other failure, which is why an expired
/// login looked like a download that simply stopped moving: the queue kept
/// re-dialling with credentials the server had already rejected.
pub fn is_auth_error(text: &str) -> bool {
    let text = text.to_lowercase();
    const NEEDLES: [&str; 14] = [
        "登录超时",
        "登录已过期",
        "登录过期",
        "登录状态",
        "登录已失效",
        "未登录",
        "重新登录",
        "重新设置 cookie",
        "unauthorized",
        "invalid sessionkey",
        "sessionkey",
        "access token",
        "鉴权失败",
        "invalid access",
    ];
    if NEEDLES.iter().any(|needle| text.contains(needle)) {
        return true;
    }
    // `cookie` alone shows up in harmless messages; these are the failures.
    text.contains("cookie")
        && ["失效", "过期", "无效", "empty", "已断开"]
            .iter()
            .any(|word| text.contains(word))
}

/// True when an error text came from reading a local file (as opposed to the
/// drive): used to add the path where the first message had none.
pub fn is_local_file_error(text: &str) -> bool {
    text.contains("文件读写失败")
        || text.contains("输入/输出错误")
        || text.contains("找不到这个文件")
        || text.contains("没有访问权限")
        || text.contains("磁盘空间不足")
}

impl From<reqwest::Error> for AppError {
    fn from(value: reqwest::Error) -> Self {
        if value.is_timeout() {
            return Self("网络超时，请检查连接".to_string());
        }
        if value.is_connect() {
            return Self("无法连接到服务器，请检查网络".to_string());
        }
        if let Some(status) = value.status() {
            return Self(match status.as_u16() {
                401 | 403 => "登录状态已失效，请重新设置 Cookie".to_string(),
                404 => "请求的内容不存在或已被删除".to_string(),
                429 => "请求过于频繁，请稍后再试".to_string(),
                code if code >= 500 => format!("服务器暂时不可用（{code}），请稍后重试"),
                code => format!("接口错误（{code}）"),
            });
        }
        Self("网络异常，请稍后重试".to_string())
    }
}

impl From<serde_json::Error> for AppError {
    fn from(value: serde_json::Error) -> Self {
        Self(format!("json: {value}"))
    }
}

impl From<tokio::task::JoinError> for AppError {
    fn from(value: tokio::task::JoinError) -> Self {
        Self(format!("task: {value}"))
    }
}

fn describe(err: &libquarkpan::QuarkPanError) -> String {
    use libquarkpan::QuarkPanError as E;
    match err {
        E::MissingField(field) => format!("缺少必要参数：{field}"),
        E::InvalidArgument(msg) => msg.clone(),
        E::Cancelled => "已取消".to_string(),
        E::Api { status, message } => match status {
            401 | 403 => "登录状态已失效，请重新设置 Cookie".to_string(),
            429 => "请求过于频繁，请稍后再试".to_string(),
            _ => format!("接口错误（{status}）：{message}"),
        },
        E::Http(e) => {
            if let Some(status) = e.status() {
                // Quark answers auth failures with a bare HTTP status, so keep the
                // message readable instead of dumping the whole request URL.
                return match status.as_u16() {
                    401 | 403 => "登录状态已失效，请重新设置 Cookie".to_string(),
                    404 => "请求的内容不存在或已被删除".to_string(),
                    429 => "请求过于频繁，请稍后再试".to_string(),
                    code if code >= 500 => format!("服务器暂时不可用（{code}），请稍后重试"),
                    code => format!("接口错误（{code}）"),
                };
            }
            if e.is_timeout() {
                "网络超时，请检查连接".to_string()
            } else if e.is_connect() {
                "无法连接到服务器，请检查网络".to_string()
            } else {
                "网络异常，请稍后重试".to_string()
            }
        }
        E::Serde(e) => format!("数据解析失败：{e}"),
        E::Io(e) => format!("文件读写失败：{e}"),
        E::HeaderValue(e) => format!("请求头无效：{e}"),
        E::UrlParse(e) => format!("地址解析失败：{e}"),
    }
}

pub type AppResult<T> = Result<T, AppError>;

#[cfg(test)]
mod io_message_tests {
    use super::*;

    fn raw(code: i32) -> std::io::Error {
        std::io::Error::from_raw_os_error(code)
    }

    #[test]
    fn an_io_error_names_the_cause_instead_of_the_number() {
        let e = raw(5);
        assert!(io_message(&e, None).contains("输入/输出错误"));
        assert!(is_local_file_error(&io_message(&e, None)));
        assert!(io_message(&raw(28), None).contains("磁盘空间不足"));
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(io_message(&missing, None).contains("找不到这个文件"));
    }

    #[test]
    fn the_path_is_appended_when_there_is_one() {
        let path = std::path::Path::new("/home/me/桌面/报表.xlsx");
        let text = io_message(&raw(5), Some(path));
        assert!(text.contains("/home/me/桌面/报表.xlsx"), "{text}");
    }

    #[test]
    fn a_dead_session_is_recognised_and_a_normal_failure_is_not() {
        for text in [
            "天翼云盘：登录超时，请重新登录。（990001）",
            "115 网盘：登录超时，请重新登录。",
            "139 登录已过期，请重新登录",
            "阿里云盘：登录状态已失效，请重新设置 Cookie",
            "123 网盘：cookie token is empty",
            "cloud189: InvalidSessionKey",
        ] {
            assert!(is_auth_error(text), "should look like a dead session: {text}");
        }
        for text in [
            "阿里云盘：请求失败（HTTP 503）",
            "网盘限流了（请求过多），等几分钟再点继续即可",
            "磁盘空间不足",
            "文件名包含非法字符",
        ] {
            assert!(!is_auth_error(text), "should not look like a dead session: {text}");
        }
    }

    #[test]
    fn a_drive_side_error_is_not_mistaken_for_a_local_one() {
        assert!(!is_local_file_error("阿里云盘：请求失败（HTTP 503）"));
    }
}
