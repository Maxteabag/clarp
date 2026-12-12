//! Protocol handlers take exactly one URL. Invites open the existing review
//! form. SSO may only use the organization already configured by this user.
use slint::ComponentHandle;

pub enum Link<'a> {
    Join(&'a str),
    SignIn,
}

pub fn parse(args: &[String]) -> Option<Link<'_>> {
    let [flag, raw] = args else { return None };
    if flag != "--pod-url" || raw.chars().any(|c| c.is_control() || c == '"') {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    if url.scheme() != "pod"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || !matches!(url.path(), "" | "/")
        || url.fragment().is_some()
    {
        return None;
    }
    match url.host_str()?.to_ascii_lowercase().as_str() {
        "org-join" => {
            let parsed = clarp_core::org_client::parse_org_join_link(raw);
            let mut endpoints = 0;
            let mut codes = 0;
            for (key, _) in url.query_pairs() {
                match key.as_ref() {
                    "code" | "invite" => codes += 1,
                    "url" | "server" | "base_url" | "baseUrl" => endpoints += 1,
                    _ => {}
                }
            }
            if codes != 1
                || parsed.code.is_empty()
                || endpoints > 1
                || (endpoints == 1 && !parsed.server_url.is_some_and(|u| u.starts_with("https://")))
            {
                return None;
            }
            Some(Link::Join(raw))
        }
        "sso" if url.query().is_none() => Some(Link::SignIn),
        _ => None,
    }
}

impl Link<'_> {
    pub fn open(self, app: &std::rc::Rc<crate::App>, window: &crate::AppWindow) {
        crate::org_view::open(app, window);
        let bridge = window.global::<crate::OrgBridge>();
        bridge.invoke_select_tab("connect".into());
        match self {
            Self::Join(raw) => bridge.set_join_input(raw.into()),
            Self::SignIn => crate::org_view::sign_in(window),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_single_protocol_arguments_reach_the_organization_view() {
        let invite = "pod://org-join?code=a%2Bb%26c&url=https%3A%2F%2Fexample.org";
        let args = |url: &str| vec!["--pod-url".to_owned(), url.to_owned()];
        assert!(matches!(parse(&args(invite)), Some(Link::Join(s)) if s == invite));
        assert!(matches!(parse(&args("pod://sso")), Some(Link::SignIn)));
        for url in [
            "pod://sso?url=https://evil.example",
            "pod://org-join",
            "pod://org-join?code=x&url=file:///a",
            "pod://org-join?code=x&invite=y",
            "pod://user@org-join?code=x",
            "pod://pair?code=x",
            "--pair",
        ] {
            assert!(parse(&args(url)).is_none());
        }
        let mut extra = args(invite);
        extra.push("--agent-terminal".into());
        assert!(parse(&extra).is_none());
    }
}
