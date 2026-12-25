# Chaos test for replicated mints: a NixOS VM test. See README.md.
{ testers
, lib
, postgresql_16
, iptables
, iproute2
, curl
  # cdk-mintd, cdk-payment-processor, cdk-mint-cli and replica_workload
, binaries
  # Faults to run, by id. Empty runs all of them.
, faults ? [ ]
, workers ? 10
,
}:
let
  mintConfig = ./mint.toml;

  common = {
    # The test cuts connections itself, next to these ports.
    networking.firewall.enable = false;
    # The blackholes match IPv4 addresses, so no traffic may use IPv6.
    networking.enableIPv6 = false;
    environment.systemPackages = [ iptables iproute2 curl ];
    virtualisation.graphics = false;
    documentation.enable = false;
  };

  mintEnvironment = {
    # A public test mnemonic. The mint holds no value.
    CDK_MINTD_MNEMONIC = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    CDK_MINTD_POSTGRES_URL = "host=infra user=cdk password=cdk dbname=livemint port=5432";
    CDK_LIVE_REDIS_URL = "redis://infra:6379";
    CDK_MINTD_DATABASE = "postgres";
  };

  mint = {
    imports = [ common ];
    virtualisation = {
      cores = 2;
      memorySize = 2048;
    };
    environment.systemPackages = [ binaries ];
    systemd.services = {
      # Creates the shared mint once. The test starts it on one node.
      mint-init = {
        environment = mintEnvironment;
        serviceConfig = {
          Type = "oneshot";
          RuntimeDirectory = "mint-init";
          ExecStart = "${binaries}/bin/cdk-mintd --work-dir /run/mint-init config init --new-mint --file ${mintConfig}";
        };
      };
      cdk-mintd = {
        wantedBy = [ "multi-user.target" ];
        wants = [ "network-online.target" ];
        after = [ "network-online.target" ];
        environment = mintEnvironment;
        # Fails until the mint exists and PostgreSQL and Redis are reachable.
        startLimitIntervalSec = 0;
        serviceConfig = {
          # Emptied on every stop, so a replica restarts with no local state.
          RuntimeDirectory = "cdk-mintd";
          ExecStartPre = "${binaries}/bin/cdk-mintd --work-dir /run/cdk-mintd config apply --file ${mintConfig}";
          ExecStart = "${binaries}/bin/cdk-mintd --work-dir /run/cdk-mintd";
          # A mint that exits cleanly on its own stays down, and the test fails.
          Restart = "on-failure";
          RestartSec = 1;
          TimeoutStopSec = 40;
        };
      };
    };
  };
in
testers.runNixOSTest {
  name = "cdk-replica-lab";
  globalTimeout = 3 * 60 * 60;

  nodes = {
    mint0 = mint;
    mint1 = mint;

    infra = {
      imports = [ common ];
      virtualisation = {
        cores = 4;
        memorySize = 4096;
        diskSize = 8192;
      };
      services.postgresql = {
        enable = true;
        package = postgresql_16;
        enableTCPIP = true;
        authentication = "host all all 192.168.1.0/24 scram-sha-256";
        initialScript = builtins.toFile "init.sql" ''
          CREATE ROLE cdk SUPERUSER LOGIN PASSWORD 'cdk';
          CREATE DATABASE livemint OWNER cdk;
        '';
      };
      # The test decides when PostgreSQL comes back.
      systemd.services.postgresql.serviceConfig.Restart = lib.mkForce "no";
      services.redis.servers.lab = {
        enable = true;
        bind = null;
        port = 6379;
        save = [ ];
        settings.protected-mode = "no";
      };
      systemd.services.payment-processor = {
        wantedBy = [ "multi-user.target" ];
        environment = {
          CDK_PAYMENT_PROCESSOR_BACKEND = "FAKEWALLET";
          CDK_PAYMENT_PROCESSOR_LISTEN_HOST = "0.0.0.0";
          CDK_PAYMENT_PROCESSOR_LISTEN_PORT = "50551";
        };
        serviceConfig = {
          RuntimeDirectory = "payment-processor";
          WorkingDirectory = "/run/payment-processor";
          ExecStart = "${binaries}/bin/cdk-payment-processor";
          Restart = "always";
        };
      };
    };

    client = {
      imports = [ common ];
      virtualisation = {
        cores = 4;
        memorySize = 4096;
      };
      systemd.services.workload = {
        environment = {
          LIVE_MINT_URLS = "http://mint0:8085,http://mint1:8085";
          # The test ends the load with the stop file. This is the limit if it
          # does not.
          LIVE_DURATION_SECS = "7200";
          LIVE_STOP_FILE = "/run/workload-stop";
          LIVE_WORKERS = toString workers;
        };
        serviceConfig = {
          Type = "exec";
          RemainAfterExit = true;
          StandardOutput = "file:/var/log/workload.log";
          StandardError = "file:/var/log/workload.log";
          ExecStart = "${binaries}/bin/replica_workload";
        };
      };
    };
  };

  testScript = ''
    FAULTS = ${builtins.toJSON faults}
    INVARIANTS = "${./invariants.sql}"
  ''
  + builtins.readFile ./test.py;
}
