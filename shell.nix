{
	pkgs ? import <nixpkgs> { },
	qpkgs ? let
		src = fetchTree (builtins.parseFlakeRef "github:Qyriad/nur-packages");
	in import src { inherit pkgs; },
	fenixLib ? let
		src = fetchTree (builtins.parseFlakeRef "github:nix-community/fenix");
	in import src { inherit pkgs; },
	fenixToolchain ? fenixLib.combine [
		(fenixLib.stable.withComponents [
			"rustc"
			"rust-std"
			"rust-docs"
			"rust-src"
			"clippy"
		])
		fenixLib.latest.cargo
		# Rustfmt is very handy to have as nightly.
		fenixLib.latest.rustfmt
	],
	launchd-run ? import ./default.nix { inherit pkgs qpkgs; },
}: let
	inherit (pkgs) lib;

	mkDevShell = package: qpkgs.callPackage package.mkDevShell { inherit fenixToolchain; };
	devShell = mkDevShell launchd-run;

	byStdenv = lib.mapAttrs (lib.const mkDevShell) launchd-run.byStdenv;

in devShell.overrideAttrs (prev: lib.recursiveUpdate prev {
	passthru = { inherit byStdenv; };
})
