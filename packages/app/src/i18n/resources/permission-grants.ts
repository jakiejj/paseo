/** Permission grants: the agent tab menu item, the picker sheet, and the agent's track pill. */
const en = {
  menuItem: "Answer permissions for…",
  untitledAgent: "Untitled agent",
  picker: {
    title: "Answer permissions for",
    intro:
      "{{agent}} can answer permission requests from the agents you tick, until it is archived.",
    submit: "Allow",
    empty: "No other agents to choose.",
    alreadyGranted: "Already allowed",
  },
  track: {
    title: "Can answer permissions for",
    pillOne: "Answers permissions for {{agent}}",
    pillMany: "Answers permissions for {{agent}} +{{more}}",
    revoke: "Revoke",
    revokeFailed: "Could not revoke: {{message}}",
  },
};

type PermissionGrantStrings = typeof en;

const ar: PermissionGrantStrings = {
  menuItem: "الرد على الأذونات لـ…",
  untitledAgent: "وكيل بلا عنوان",
  picker: {
    title: "الرد على الأذونات لـ",
    intro: "يمكن لـ {{agent}} الرد على طلبات الأذونات من الوكلاء الذين تحددهم، حتى تتم أرشفته.",
    submit: "سماح",
    empty: "لا يوجد وكلاء آخرون للاختيار.",
    alreadyGranted: "مسموح بالفعل",
  },
  track: {
    title: "يمكنه الرد على الأذونات لـ",
    pillOne: "يرد على الأذونات لـ {{agent}}",
    pillMany: "يرد على الأذونات لـ {{agent}} +{{more}}",
    revoke: "إلغاء",
    revokeFailed: "تعذر الإلغاء: {{message}}",
  },
};

const es: PermissionGrantStrings = {
  menuItem: "Responder permisos de…",
  untitledAgent: "Agente sin título",
  picker: {
    title: "Responder permisos de",
    intro:
      "{{agent}} puede responder las solicitudes de permiso de los agentes que marques, hasta que se archive.",
    submit: "Permitir",
    empty: "No hay otros agentes para elegir.",
    alreadyGranted: "Ya permitido",
  },
  track: {
    title: "Puede responder permisos de",
    pillOne: "Responde permisos de {{agent}}",
    pillMany: "Responde permisos de {{agent}} +{{more}}",
    revoke: "Revocar",
    revokeFailed: "No se pudo revocar: {{message}}",
  },
};

const fr: PermissionGrantStrings = {
  menuItem: "Répondre aux autorisations de…",
  untitledAgent: "Agent sans titre",
  picker: {
    title: "Répondre aux autorisations de",
    intro:
      "{{agent}} peut répondre aux demandes d'autorisation des agents que vous cochez, jusqu'à son archivage.",
    submit: "Autoriser",
    empty: "Aucun autre agent à choisir.",
    alreadyGranted: "Déjà autorisé",
  },
  track: {
    title: "Peut répondre aux autorisations de",
    pillOne: "Répond aux autorisations de {{agent}}",
    pillMany: "Répond aux autorisations de {{agent}} +{{more}}",
    revoke: "Révoquer",
    revokeFailed: "Impossible de révoquer : {{message}}",
  },
};

const ja: PermissionGrantStrings = {
  menuItem: "権限リクエストへの応答を許可…",
  untitledAgent: "無題のエージェント",
  picker: {
    title: "権限リクエストに応答する対象",
    intro:
      "{{agent}} は、アーカイブされるまで、チェックしたエージェントの権限リクエストに応答できます。",
    submit: "許可",
    empty: "選択できる他のエージェントはありません。",
    alreadyGranted: "許可済み",
  },
  track: {
    title: "権限リクエストに応答できる対象",
    pillOne: "{{agent}} の権限リクエストに応答",
    pillMany: "{{agent}} +{{more}} の権限リクエストに応答",
    revoke: "取り消す",
    revokeFailed: "取り消せませんでした: {{message}}",
  },
};

const ko: PermissionGrantStrings = {
  menuItem: "권한 요청 응답 허용…",
  untitledAgent: "제목 없는 에이전트",
  picker: {
    title: "권한 요청에 응답할 대상",
    intro: "{{agent}}은(는) 보관될 때까지 선택한 에이전트의 권한 요청에 응답할 수 있습니다.",
    submit: "허용",
    empty: "선택할 다른 에이전트가 없습니다.",
    alreadyGranted: "이미 허용됨",
  },
  track: {
    title: "권한 요청에 응답할 수 있는 대상",
    pillOne: "{{agent}}의 권한 요청에 응답",
    pillMany: "{{agent}} +{{more}}의 권한 요청에 응답",
    revoke: "취소",
    revokeFailed: "취소하지 못했습니다: {{message}}",
  },
};

const ptBR: PermissionGrantStrings = {
  menuItem: "Responder permissões de…",
  untitledAgent: "Agente sem título",
  picker: {
    title: "Responder permissões de",
    intro:
      "{{agent}} pode responder às solicitações de permissão dos agentes que você marcar, até ser arquivado.",
    submit: "Permitir",
    empty: "Nenhum outro agente para escolher.",
    alreadyGranted: "Já permitido",
  },
  track: {
    title: "Pode responder permissões de",
    pillOne: "Responde permissões de {{agent}}",
    pillMany: "Responde permissões de {{agent}} +{{more}}",
    revoke: "Revogar",
    revokeFailed: "Não foi possível revogar: {{message}}",
  },
};

const ru: PermissionGrantStrings = {
  menuItem: "Отвечать на запросы разрешений…",
  untitledAgent: "Агент без названия",
  picker: {
    title: "Отвечать на запросы разрешений",
    intro:
      "{{agent}} может отвечать на запросы разрешений отмеченных агентов, пока его не архивируют.",
    submit: "Разрешить",
    empty: "Других агентов для выбора нет.",
    alreadyGranted: "Уже разрешено",
  },
  track: {
    title: "Может отвечать на запросы разрешений",
    pillOne: "Отвечает за {{agent}}",
    pillMany: "Отвечает за {{agent}} +{{more}}",
    revoke: "Отозвать",
    revokeFailed: "Не удалось отозвать: {{message}}",
  },
};

const zhCN: PermissionGrantStrings = {
  menuItem: "代为回应权限请求…",
  untitledAgent: "未命名 Agent",
  picker: {
    title: "代为回应权限请求",
    intro: "在归档之前，{{agent}} 可以回应你勾选的 Agent 的权限请求。",
    submit: "允许",
    empty: "没有其他可选的 Agent。",
    alreadyGranted: "已允许",
  },
  track: {
    title: "可代为回应权限请求",
    pillOne: "代 {{agent}} 回应权限请求",
    pillMany: "代 {{agent}} +{{more}} 回应权限请求",
    revoke: "撤销",
    revokeFailed: "无法撤销：{{message}}",
  },
};

export const permissionGrants: Record<
  "en" | "ar" | "es" | "fr" | "ja" | "ko" | "pt-BR" | "ru" | "zh-CN",
  PermissionGrantStrings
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
