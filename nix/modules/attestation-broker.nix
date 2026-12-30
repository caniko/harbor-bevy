{
  config,
  lib,
  utils,
  ...
}: let
  cfg = config.services.attestation-broker;
  inherit (lib) mkOption types;
  appId = types.ints.between 1 4294967295;
  credential = types.strMatching "/[^\n\r]*";
  isRuntimePath = path:
    builtins.isString path
    && lib.hasPrefix "/" path
    && path != "/"
    && !(lib.hasSuffix "/" path)
    && !(lib.hasInfix "//" path)
    && lib.all (segment: segment != "." && segment != "..") (lib.splitString "/" path)
    && path != "/nix/store"
    && !(lib.hasPrefix "/nix/store/" path)
    && !(lib.hasSuffix "\\" path)
    && builtins.match ".*[[:space:]].*" path == null;
  escapedOperatorTokenPath =
    if cfg.operatorTokenFile == null
    then null
    else lib.replaceStrings ["%"] ["%%"] cfg.operatorTokenFile;
  credentials = {
    token-hmac-key = cfg.tokenHmacKeyFile;
    detritus-token = cfg.detritusTokenFile;
    steam-web-api-key = cfg.steamWebApiKeyFile;
    play-integrity-service-account = cfg.playIntegrityServiceAccountFile;
    operator-token = cfg.operatorTokenFile;
  };
in {
  options.services.attestation-broker = {
    enable = lib.mkEnableOption "the platform attestation broker";
    package = mkOption {
      type = types.package;
      description = "Package providing bin/attestation-broker.";
    };
    bind = mkOption {
      type = types.nonEmptyStr;
      default = "127.0.0.1:8080";
      description = "HTTP bind address and port.";
    };
    steamAppId = mkOption {
      type = appId;
      description = "Legacy single Steam AppID, used only when steamAppIds is unset.";
    };
    steamAppIds = mkOption {
      type = types.addCheck (types.nonEmptyListOf appId) (ids: lib.unique ids == ids);
      default = [cfg.steamAppId];
      defaultText = lib.literalExpression "[ config.services.attestation-broker.steamAppId ]";
      example = [4361970 4377140];
      description = "Distinct Steam AppIDs accepted in order for ticket verification.";
    };
    playPackage = mkOption {
      type = types.nonEmptyStr;
      description = "Android package name accepted by Play Integrity verification.";
    };
    playAgeHashDomain = mkOption {
      type = types.nonEmptyStr;
      description = "Client-matching domain separator for the Play age-attestation request hash.";
    };
    steamWebApiKeyFile = mkOption {
      type = types.nullOr credential;
      default = null;
      description = "Runtime credential file for the Steam publisher Web API key; null disables Steam verification.";
    };
    playIntegrityServiceAccountFile = mkOption {
      type = types.nullOr credential;
      default = null;
      description = "Runtime service-account JSON for the playintegrity OAuth scope only; null disables Play verification.";
    };
    playIntegrityMaxDailyDecodes = mkOption {
      type = types.ints.between 0 10000;
      default = 9000;
      description = "Maximum Play Integrity decode attempts per UTC day, including failures. Zero blocks all decodes.";
    };
    tokenHmacKeyFile = mkOption {
      type = credential;
      description = "Runtime credential file for the broker's token HMAC key.";
    };
    detritusTokenFile = mkOption {
      type = credential;
      description = "Runtime credential file for the telemetry upstream token.";
    };
    operatorTokenFile = mkOption {
      type = types.nullOr types.str;
      default = null;
      description = "Runtime credential file for the deny-rule operator bearer token; null disables operator routes (503).";
    };
    detritusUrl = mkOption {
      type = types.nonEmptyStr;
      default = "http://127.0.0.1:4317";
      description = "Telemetry upstream URL.";
    };
    detritusProject = mkOption {
      type = types.nonEmptyStr;
      description = "Detritus project used for diagnostic uploads and purges.";
    };
    diagnosticsNamespace = mkOption {
      type = types.strMatching "[A-Za-z0-9_.-]+";
      description = "Client-matching namespace for diagnostic deletion signatures and source IDs.";
    };
    detritusPurgeUrl = mkOption {
      type = types.nullOr types.nonEmptyStr;
      default = null;
      description = "Override the purge endpoint; null appends /v1/admin/purge-source to detritusUrl.";
    };
    repurgeOnStart = mkOption {
      type = types.bool;
      default = false;
      description = "Re-arm retained deletions on startup after restoring an upstream backup. Disable after recovery.";
    };
    clientIpHeader = mkOption {
      type = types.nullOr (types.strMatching "[!#$%&'*+.^_`|~0-9A-Za-z-]+");
      default = null;
      example = "X-Proxy-Client-IP";
      description = ''
        Header overwritten with one bare client IP by a trusted loopback proxy.
        Missing, repeated or malformed values (including address lists) are
        rejected on public POSTs. Null keys rate limits on the socket peer.
      '';
    };
    stateDir = mkOption {
      type = types.strMatching "[A-Za-z0-9_][A-Za-z0-9_.-]*";
      default = "attestation-broker";
      description = "Persistent systemd state directory name under /var/lib.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.operatorTokenFile == null || isRuntimePath cfg.operatorTokenFile;
        message = "services.attestation-broker.operatorTokenFile must be an absolute runtime path outside /nix/store.";
      }
    ];
    systemd.services.attestation-broker = {
      description = "Platform attestation broker";
      after = ["network-online.target"];
      wants = ["network-online.target"];
      wantedBy = ["multi-user.target"];
      unitConfig = lib.optionalAttrs (escapedOperatorTokenPath != null) {
        AssertPathIsDirectory = "!${escapedOperatorTokenPath}";
      };
      environment =
        {
          TOKEN_HMAC_KEY_FILE = "%d/token-hmac-key";
          DETRITUS_TOKEN_FILE = "%d/detritus-token";
          STEAM_APP_IDS = lib.concatMapStringsSep "," toString cfg.steamAppIds;
          PLAY_INTEGRITY_MAX_DAILY_DECODES = toString cfg.playIntegrityMaxDailyDecodes;
        }
        // lib.optionalAttrs (cfg.steamWebApiKeyFile != null) {
          STEAM_WEB_API_KEY_FILE = "%d/steam-web-api-key";
        }
        // lib.optionalAttrs (cfg.playIntegrityServiceAccountFile != null) {
          PLAY_INTEGRITY_SERVICE_ACCOUNT_FILE = "%d/play-integrity-service-account";
        }
        // lib.optionalAttrs (escapedOperatorTokenPath != null) {
          OPERATOR_TOKEN_FILE = "%d/operator-token";
        };
      serviceConfig = {
        ExecStart = utils.escapeSystemdExecArgs (
          [
            "${cfg.package}/bin/attestation-broker"
            "--bind"
            cfg.bind
            "--play-package"
            cfg.playPackage
            "--play-age-hash-domain"
            cfg.playAgeHashDomain
            "--detritus-url"
            cfg.detritusUrl
            "--detritus-project"
            cfg.detritusProject
            "--diagnostics-namespace"
            cfg.diagnosticsNamespace
            "--data-dir"
            "/var/lib/${cfg.stateDir}"
          ]
          ++ lib.optionals (cfg.detritusPurgeUrl != null) ["--detritus-purge-url" cfg.detritusPurgeUrl]
          ++ lib.optional cfg.repurgeOnStart "--repurge-on-start"
          ++ lib.optionals (cfg.clientIpHeader != null) ["--client-ip-header" cfg.clientIpHeader]
        );
        LoadCredential =
          lib.mapAttrsToList
          (name: path: "${name}:${lib.replaceStrings ["%"] ["%%"] path}")
          (lib.filterAttrs (_: path: path != null) credentials);
        DynamicUser = true;
        StateDirectory = cfg.stateDir;
        Restart = "on-failure";
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        PrivateDevices = true;
        NoNewPrivileges = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        LockPersonality = true;
      };
    };
  };
}
