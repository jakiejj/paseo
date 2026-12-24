/** Paseo RS remote access: the relay card on the host page and relay pairing errors. */
const en = {
  title: "Remote access",
  label: "Remote access (relay)",
  off: "Reach this host from any network. The relay carries encrypted traffic it can't read.",
  connecting: "Connecting to {{endpoint}}…",
  connected: "Connected to {{endpoint}}",
  disconnected: "Can't reach {{endpoint}}",
  loadFailed: "Couldn't load the relay's state",
  useHere: "Use on this device",
  useHereHint: "Connects through the relay when your network can't reach this host.",
  useHereOffHint:
    "Turns the relay on, then connects through it when your network can't reach this host.",
  useHereAction: "Add",
  inUse: "This device can connect through the relay.",
  confirmTitle: "Turn off remote access?",
  confirmMessage:
    "This device is connected through the relay and will lose its connection to this host.",
  confirmAction: "Turn off",
  otherRuntime:
    "This pairing link is for a host that isn't running Paseo RS. This app pairs with Paseo RS hosts only.",
  offerTitle: "Use this phone away from home too?",
  offerMessage:
    "This turns on the relay for {{host}}, so your phone can reach it from any network. The traffic is end-to-end encrypted, and the relay can't read it.",
  offerAccept: "Turn on",
  offerDecline: "Not now",
  offerFailedTitle: "Remote access isn't set up",
  offerFailedMessage: "{{error}}\n\nYou can try again in this host's Daemon settings.",
};

type RustRelayStrings = typeof en;

const ar: RustRelayStrings = {
  title: "الوصول عن بُعد",
  label: "الوصول عن بُعد (المرحّل)",
  off: "صِل إلى هذا المضيف من أي شبكة. ينقل المرحّل بيانات مشفّرة لا يمكنه قراءتها.",
  connecting: "جارٍ الاتصال بـ {{endpoint}}…",
  connected: "متصل بـ {{endpoint}}",
  disconnected: "تعذّر الوصول إلى {{endpoint}}",
  loadFailed: "تعذّر تحميل حالة المرحّل",
  useHere: "الاستخدام على هذا الجهاز",
  useHereHint: "يتصل عبر المرحّل عندما لا تستطيع شبكتك الوصول إلى هذا المضيف.",
  useHereOffHint: "يشغّل المرحّل، ثم يتصل عبره عندما لا تستطيع شبكتك الوصول إلى هذا المضيف.",
  useHereAction: "إضافة",
  inUse: "يمكن لهذا الجهاز الاتصال عبر المرحّل.",
  confirmTitle: "إيقاف الوصول عن بُعد؟",
  confirmMessage: "هذا الجهاز متصل عبر المرحّل وسيفقد اتصاله بهذا المضيف.",
  confirmAction: "إيقاف",
  otherRuntime: "رابط الاقتران هذا لمضيف لا يشغّل Paseo RS. يقترن هذا التطبيق بمضيفات Paseo RS فقط.",
  offerTitle: "هل تريد استخدام هذا الهاتف خارج المنزل أيضًا؟",
  offerMessage:
    "سيُشغّل هذا المرحّل على {{host}} ليصل إليه هاتفك من أي شبكة. البيانات مشفّرة من طرف إلى طرف، ولا يمكن للمرحّل قراءتها.",
  offerAccept: "تشغيل",
  offerDecline: "ليس الآن",
  offerFailedTitle: "لم يتم إعداد الوصول عن بُعد",
  offerFailedMessage: "{{error}}\n\nيمكنك المحاولة مرة أخرى من إعدادات Daemon لهذا المضيف.",
};

const es: RustRelayStrings = {
  title: "Acceso remoto",
  label: "Acceso remoto (relay)",
  off: "Accede a este host desde cualquier red. El relay transporta tráfico cifrado que no puede leer.",
  connecting: "Conectando a {{endpoint}}…",
  connected: "Conectado a {{endpoint}}",
  disconnected: "No se puede acceder a {{endpoint}}",
  loadFailed: "No se pudo cargar el estado del relay",
  useHere: "Usar en este dispositivo",
  useHereHint: "Se conecta por el relay cuando tu red no llega a este host.",
  useHereOffHint: "Activa el relay y se conecta por él cuando tu red no llega a este host.",
  useHereAction: "Añadir",
  inUse: "Este dispositivo puede conectarse por el relay.",
  confirmTitle: "¿Desactivar el acceso remoto?",
  confirmMessage:
    "Este dispositivo está conectado por el relay y perderá la conexión con este host.",
  confirmAction: "Desactivar",
  otherRuntime:
    "Este enlace de emparejamiento es de un host que no ejecuta Paseo RS. Esta app solo se empareja con hosts de Paseo RS.",
  offerTitle: "¿Usar este teléfono también fuera de casa?",
  offerMessage:
    "Esto activa el relay en {{host}} para que tu teléfono pueda acceder desde cualquier red. El tráfico va cifrado de extremo a extremo y el relay no puede leerlo.",
  offerAccept: "Activar",
  offerDecline: "Ahora no",
  offerFailedTitle: "No se configuró el acceso remoto",
  offerFailedMessage:
    "{{error}}\n\nPuedes volver a intentarlo en los ajustes de Daemon de este host.",
};

const fr: RustRelayStrings = {
  title: "Accès à distance",
  label: "Accès à distance (relais)",
  off: "Accédez à cet hôte depuis n’importe quel réseau. Le relais transporte un trafic chiffré qu’il ne peut pas lire.",
  connecting: "Connexion à {{endpoint}}…",
  connected: "Connecté à {{endpoint}}",
  disconnected: "Impossible de joindre {{endpoint}}",
  loadFailed: "Impossible de charger l’état du relais",
  useHere: "Utiliser sur cet appareil",
  useHereHint: "Se connecte par le relais quand votre réseau ne peut pas joindre cet hôte.",
  useHereOffHint:
    "Active le relais, puis se connecte par celui-ci quand votre réseau ne peut pas joindre cet hôte.",
  useHereAction: "Ajouter",
  inUse: "Cet appareil peut se connecter par le relais.",
  confirmTitle: "Désactiver l’accès à distance ?",
  confirmMessage: "Cet appareil est connecté par le relais et perdra sa connexion à cet hôte.",
  confirmAction: "Désactiver",
  otherRuntime:
    "Ce lien d’association concerne un hôte qui n’exécute pas Paseo RS. Cette app s’associe uniquement aux hôtes Paseo RS.",
  offerTitle: "Utiliser aussi ce téléphone hors de chez vous ?",
  offerMessage:
    "Cela active le relay sur {{host}} pour que votre téléphone y accède depuis n'importe quel réseau. Le trafic est chiffré de bout en bout et le relay ne peut pas le lire.",
  offerAccept: "Activer",
  offerDecline: "Pas maintenant",
  offerFailedTitle: "L'accès à distance n'est pas configuré",
  offerFailedMessage: "{{error}}\n\nVous pouvez réessayer dans les réglages Daemon de cet hôte.",
};

const ja: RustRelayStrings = {
  title: "リモートアクセス",
  label: "リモートアクセス（リレー）",
  off: "どのネットワークからでもこのホストに接続できます。リレーは内容を読めない暗号化された通信を中継します。",
  connecting: "{{endpoint}} に接続中…",
  connected: "{{endpoint}} に接続済み",
  disconnected: "{{endpoint}} に接続できません",
  loadFailed: "リレーの状態を読み込めませんでした",
  useHere: "このデバイスで使う",
  useHereHint: "ネットワークからこのホストに届かないときにリレー経由で接続します。",
  useHereOffHint:
    "リレーをオンにし、ネットワークからこのホストに届かないときにリレー経由で接続します。",
  useHereAction: "追加",
  inUse: "このデバイスはリレー経由で接続できます。",
  confirmTitle: "リモートアクセスをオフにしますか？",
  confirmMessage: "このデバイスはリレー経由で接続しているため、このホストとの接続が切れます。",
  confirmAction: "オフにする",
  otherRuntime:
    "このペアリングリンクは Paseo RS を実行していないホストのものです。このアプリは Paseo RS ホストとのみペアリングできます。",
  offerTitle: "外出先でもこのスマートフォンを使いますか？",
  offerMessage:
    "{{host}} のリレーをオンにして、どのネットワークからでも接続できるようにします。通信はエンドツーエンドで暗号化され、リレーは内容を読み取れません。",
  offerAccept: "オンにする",
  offerDecline: "今はしない",
  offerFailedTitle: "リモートアクセスを設定できませんでした",
  offerFailedMessage: "{{error}}\n\nこのホストの Daemon 設定からもう一度試せます。",
};

const ko: RustRelayStrings = {
  title: "원격 액세스",
  label: "원격 액세스(릴레이)",
  off: "어느 네트워크에서든 이 호스트에 연결합니다. 릴레이는 내용을 읽을 수 없는 암호화된 트래픽을 전달합니다.",
  connecting: "{{endpoint}}에 연결 중…",
  connected: "{{endpoint}}에 연결됨",
  disconnected: "{{endpoint}}에 연결할 수 없음",
  loadFailed: "릴레이 상태를 불러오지 못했습니다",
  useHere: "이 기기에서 사용",
  useHereHint: "네트워크에서 이 호스트에 연결할 수 없을 때 릴레이로 연결합니다.",
  useHereOffHint: "릴레이를 켜고, 네트워크에서 이 호스트에 연결할 수 없을 때 릴레이로 연결합니다.",
  useHereAction: "추가",
  inUse: "이 기기는 릴레이로 연결할 수 있습니다.",
  confirmTitle: "원격 액세스를 끌까요?",
  confirmMessage: "이 기기는 릴레이로 연결되어 있어 이 호스트와의 연결이 끊어집니다.",
  confirmAction: "끄기",
  otherRuntime:
    "이 페어링 링크는 Paseo RS를 실행하지 않는 호스트의 링크입니다. 이 앱은 Paseo RS 호스트와만 페어링합니다.",
  offerTitle: "집 밖에서도 이 휴대폰을 사용할까요?",
  offerMessage:
    "{{host}}의 릴레이를 켜서 휴대폰이 어떤 네트워크에서든 연결할 수 있게 합니다. 트래픽은 종단 간 암호화되며 릴레이는 내용을 읽을 수 없습니다.",
  offerAccept: "켜기",
  offerDecline: "나중에",
  offerFailedTitle: "원격 액세스를 설정하지 못했습니다",
  offerFailedMessage: "{{error}}\n\n이 호스트의 Daemon 설정에서 다시 시도할 수 있습니다.",
};

const ptBR: RustRelayStrings = {
  title: "Acesso remoto",
  label: "Acesso remoto (relay)",
  off: "Acesse este host de qualquer rede. O relay transporta tráfego criptografado que ele não consegue ler.",
  connecting: "Conectando a {{endpoint}}…",
  connected: "Conectado a {{endpoint}}",
  disconnected: "Não foi possível acessar {{endpoint}}",
  loadFailed: "Não foi possível carregar o estado do relay",
  useHere: "Usar neste dispositivo",
  useHereHint: "Conecta pelo relay quando sua rede não alcança este host.",
  useHereOffHint: "Ativa o relay e conecta por ele quando sua rede não alcança este host.",
  useHereAction: "Adicionar",
  inUse: "Este dispositivo pode se conectar pelo relay.",
  confirmTitle: "Desativar o acesso remoto?",
  confirmMessage: "Este dispositivo está conectado pelo relay e perderá a conexão com este host.",
  confirmAction: "Desativar",
  otherRuntime:
    "Este link de pareamento é de um host que não executa o Paseo RS. Este app só pareia com hosts do Paseo RS.",
  offerTitle: "Usar este celular também fora de casa?",
  offerMessage:
    "Isso ativa o relay em {{host}} para que seu celular o acesse de qualquer rede. O tráfego é criptografado de ponta a ponta e o relay não consegue lê-lo.",
  offerAccept: "Ativar",
  offerDecline: "Agora não",
  offerFailedTitle: "O acesso remoto não foi configurado",
  offerFailedMessage:
    "{{error}}\n\nVocê pode tentar de novo nas configurações de Daemon deste host.",
};

const ru: RustRelayStrings = {
  title: "Удалённый доступ",
  label: "Удалённый доступ (relay)",
  off: "Подключайтесь к этому хосту из любой сети. Relay передаёт зашифрованный трафик и не может его прочитать.",
  connecting: "Подключение к {{endpoint}}…",
  connected: "Подключено к {{endpoint}}",
  disconnected: "Не удаётся подключиться к {{endpoint}}",
  loadFailed: "Не удалось загрузить состояние relay",
  useHere: "Использовать на этом устройстве",
  useHereHint: "Подключается через relay, когда хост недоступен из вашей сети.",
  useHereOffHint: "Включает relay и подключается через него, когда хост недоступен из вашей сети.",
  useHereAction: "Добавить",
  inUse: "Это устройство может подключаться через relay.",
  confirmTitle: "Отключить удалённый доступ?",
  confirmMessage: "Это устройство подключено через relay и потеряет связь с этим хостом.",
  confirmAction: "Отключить",
  otherRuntime:
    "Эта ссылка для сопряжения ведёт на хост без Paseo RS. Это приложение подключается только к хостам Paseo RS.",
  offerTitle: "Использовать этот телефон и вне дома?",
  offerMessage:
    "Это включит relay на {{host}}, чтобы телефон мог подключаться из любой сети. Трафик защищён сквозным шифрованием, и relay не может его прочитать.",
  offerAccept: "Включить",
  offerDecline: "Не сейчас",
  offerFailedTitle: "Удалённый доступ не настроен",
  offerFailedMessage: "{{error}}\n\nПовторить попытку можно в настройках Daemon этого хоста.",
};

const zhCN: RustRelayStrings = {
  title: "远程访问",
  label: "远程访问（中继）",
  off: "从任何网络连接此主机。中继只传输它无法读取的加密流量。",
  connecting: "正在连接 {{endpoint}}…",
  connected: "已连接 {{endpoint}}",
  disconnected: "无法连接 {{endpoint}}",
  loadFailed: "无法加载中继状态",
  useHere: "在此设备上使用",
  useHereHint: "当你的网络无法访问此主机时，通过中继连接。",
  useHereOffHint: "开启中继，并在你的网络无法访问此主机时通过中继连接。",
  useHereAction: "添加",
  inUse: "此设备可以通过中继连接。",
  confirmTitle: "关闭远程访问？",
  confirmMessage: "此设备正通过中继连接，关闭后将与此主机断开连接。",
  confirmAction: "关闭",
  otherRuntime: "此配对链接来自未运行 Paseo RS 的主机。此应用只能与 Paseo RS 主机配对。",
  offerTitle: "外出时也使用这部手机？",
  offerMessage:
    "这会为 {{host}} 开启中继，让手机可以从任何网络连接。流量经过端到端加密，中继无法读取。",
  offerAccept: "开启",
  offerDecline: "暂不",
  offerFailedTitle: "未能设置远程访问",
  offerFailedMessage: "{{error}}\n\n你可以在此主机的 Daemon 设置中重试。",
};

export const rustRelay: Record<
  "en" | "ar" | "es" | "fr" | "ja" | "ko" | "pt-BR" | "ru" | "zh-CN",
  RustRelayStrings
> = {
  en,
  ar,
  es,
  fr,
  ja,
  ko,
  "pt-BR": ptBR,
  ru,
  "zh-CN": zhCN,
};
