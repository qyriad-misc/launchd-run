# qpkgs.callPackage
{
	lib,
	stdlib,
	stdenv,
	rustHooks,
	rustPlatform,
	cargo,
	clippy,
	versionCheckHook,
}: let
	cargoPackage = (lib.importTOML ./Cargo.toml).package;
in stdlib.makePackage stdenv (finalAttrs: let
	self = finalAttrs.finalPackage;
in {
	pname = cargoPackage.name;
	version = cargoPackage.version;

	src = lib.fileset.toSource {
		root = ./.;
		fileset = lib.fileset.unions [
			./Cargo.toml
			./Cargo.lock
			./src
			# The end-to-end tests are ignored by default, so this only compiles them.
			# They need a real launchd, which a build doesn't get.
			./tests
		];
	};

	cargoDeps = rustPlatform.importCargoLock {
		lockFile = ./Cargo.lock;
	};

	versionCheckProgramArg = "--version";

	nativeBuildInputs = rustHooks.asList ++ [
		cargo
	];

	nativeInstallCheckInputs = [
		versionCheckHook
	];

	passthru.mkDevShell = {
		mkShell,
		fenixToolchain,
		linkFarm,
		cargo,
	}: let
		mkShell' = mkShell.override { inherit stdenv; };
		# Fenix's Cargo doesn't have completions, but Nixpkgs' does.
		cargoCompletions = linkFarm "cargo-bash-completions" {
			"share/bash-completion" = cargo + "/share/bash-completion";
		};
	in mkShell' {
		name = lib.suffixName self "devshell";
		inputsFrom = [ self ];
		packages = [
			stdenv.cc
			fenixToolchain
			cargoCompletions
		];

		passthru = { inherit cargoCompletions; };
	};

	passthru.tests.clippy = self.overrideAttrs (prev: {
		pname = "${self.pname}-clippy";

		nativeCheckInputs = prev.nativeCheckInputs or [ ] ++ [
			clippy
		];

		dontConfigure = true;
		dontBuild = true;
		doCheck = true;
		dontFixup = true;
		# There is nothing installed for versionCheckHook to run.
		doInstallCheck = false;

		checkPhase = lib.dedent ''
			echo "cargoClippyPhase()"
			cargo clippy --all-targets --profile "$cargoCheckType" -- --deny warnings
		'';

		installPhase = lib.dedent ''
			touch "$out"
		'';
	});

	meta = {
		homepage = "https://github.com/qyriad-misc/launchd-run";
		description = cargoPackage.description;
		maintainers = with lib.maintainers; [ qyriad ];
		license = with lib.licenses; [ eupl12 ];
		sourceProvenance = with lib.sourceTypes; [ fromSource ];
		platforms = lib.platforms.darwin;
		mainProgram = "launchd-run";
	};
})
