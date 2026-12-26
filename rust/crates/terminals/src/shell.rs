use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

const ZSHENV: &str = r#"typeset -g _paseo_zdotdir="$ZDOTDIR"
typeset -g _paseo_user_zdotdir="${PASEO_ZSH_ZDOTDIR:-$HOME}"
typeset -g _paseo_zdotdir_set="${PASEO_ZSH_ZDOTDIR:+1}"
unset PASEO_ZSH_ZDOTDIR
# After a user file: keep a ZDOTDIR it chose, and point zsh back at the shims.
_paseo_zdotdir_back() {
  if [[ "${ZDOTDIR-}" != "$_paseo_user_zdotdir" ]]; then
    _paseo_user_zdotdir="${ZDOTDIR:-$HOME}"
    _paseo_zdotdir_set="${ZDOTDIR:+1}"
  fi
  ZDOTDIR="$_paseo_zdotdir"
}
# After the last startup file: the user's ZDOTDIR for good.
_paseo_zdotdir_done() {
  if [[ -n "$_paseo_zdotdir_set" ]]; then
    export ZDOTDIR="$_paseo_user_zdotdir"
  else
    unset ZDOTDIR
  fi
  unset _paseo_zdotdir _paseo_user_zdotdir _paseo_zdotdir_set
}
ZDOTDIR="$_paseo_user_zdotdir"
if [[ "$ZDOTDIR" != "$_paseo_zdotdir" && -f "$ZDOTDIR/.zshenv" ]]; then
  . "$ZDOTDIR/.zshenv"
fi
_paseo_zdotdir_back
"#;

const ZPROFILE: &str = r#"ZDOTDIR="$_paseo_user_zdotdir"
if [[ "$ZDOTDIR" != "$_paseo_zdotdir" && -f "$ZDOTDIR/.zprofile" ]]; then
  . "$ZDOTDIR/.zprofile"
fi
_paseo_zdotdir_back
"#;

const ZSHRC: &str = r#"ZDOTDIR="$_paseo_user_zdotdir"
if [[ "$ZDOTDIR" != "$_paseo_zdotdir" && -f "$ZDOTDIR/.zshrc" ]]; then
  . "$ZDOTDIR/.zshrc"
fi
_paseo_zdotdir_back
autoload -Uz add-zsh-hook
typeset -g _paseo_running=0
_paseo_precmd() {
  local s=$?
  if [[ $_paseo_running == 1 ]]; then printf '\e]633;D;%s\a' "$s"; fi
  _paseo_running=0
  printf '\e]633;A\a'
  return $s
}
_paseo_preexec() {
  _paseo_running=1
  printf '\e]633;C\a'
}
add-zsh-hook precmd _paseo_precmd
add-zsh-hook preexec _paseo_preexec
if [[ ! -o login ]]; then
  _paseo_zdotdir_done
  unfunction _paseo_zdotdir_back _paseo_zdotdir_done
fi
"#;

const ZLOGIN: &str = r#"ZDOTDIR="$_paseo_user_zdotdir"
if [[ "$ZDOTDIR" != "$_paseo_zdotdir" && -f "$ZDOTDIR/.zlogin" ]]; then
  . "$ZDOTDIR/.zlogin"
fi
_paseo_zdotdir_back
_paseo_zdotdir_done
unfunction _paseo_zdotdir_back _paseo_zdotdir_done
"#;

const BASHRC: &str = r#"if [[ -n "${PASEO_BASH_LOGIN-}" ]]; then
  unset PASEO_BASH_LOGIN
  if [[ -r /etc/profile ]]; then . /etc/profile; fi
  for _paseo_f in ~/.bash_profile ~/.bash_login ~/.profile; do
    if [[ -r $_paseo_f ]]; then . "$_paseo_f"; break; fi
  done
  unset _paseo_f
elif [[ -r ~/.bashrc ]]; then
  . ~/.bashrc
fi
_paseo_precmd() {
  local s=$?
  if [[ ${_paseo_running-} == 1 ]]; then printf '\e]633;D;%s\a' "$s"; fi
  _paseo_running=0
  printf '\e]633;A\a'
  return $s
}
PROMPT_COMMAND="_paseo_precmd${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
if (( BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 4) )); then
  PS0="${PS0-}"'\e]633;C\a${_paseo_none[_paseo_running=1]-}'
else
  _paseo_preexec() {
    if [[ ${_paseo_armed-} == 1 ]]; then
      _paseo_armed=0
      if [[ $BASH_COMMAND != _paseo_precmd ]]; then
        _paseo_running=1
        printf '\e]633;C\a'
      fi
    fi
    return 0
  }
  trap _paseo_preexec DEBUG
  PROMPT_COMMAND="$PROMPT_COMMAND;_paseo_armed=1"
fi
"#;

pub fn install(dir: PathBuf) -> io::Result<PathBuf> {
    let zsh = dir.join("zsh");
    std::fs::create_dir_all(&zsh)?;
    for (name, body) in [
        (".zshenv", ZSHENV),
        (".zprofile", ZPROFILE),
        (".zshrc", ZSHRC),
        (".zlogin", ZLOGIN),
    ] {
        std::fs::write(zsh.join(name), body)?;
    }
    std::fs::write(dir.join("bash.rc"), BASHRC)?;
    Ok(dir)
}

pub fn wrap(
    dir: &Path,
    program: &str,
    args: &[String],
    env: &mut BTreeMap<String, String>,
) -> Option<Vec<String>> {
    let login = match args {
        [] => false,
        [a] if a == "-l" || a == "--login" => true,
        _ => return None,
    };
    match Path::new(program).file_name().and_then(|n| n.to_str()) {
        Some("zsh") => {
            let user_zdotdir = env
                .get("ZDOTDIR")
                .cloned()
                .or_else(|| std::env::var("ZDOTDIR").ok())
                .unwrap_or_default();
            env.insert("PASEO_ZSH_ZDOTDIR".into(), user_zdotdir);
            env.insert("ZDOTDIR".into(), dir.join("zsh").to_string_lossy().into());
            Some(args.to_vec())
        }
        Some("bash") => {
            if login {
                env.insert("PASEO_BASH_LOGIN".into(), "1".into());
            }
            Some(vec![
                "--rcfile".into(),
                dir.join("bash.rc").to_string_lossy().into(),
            ])
        }
        _ => None,
    }
}
