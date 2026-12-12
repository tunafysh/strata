
import * as vscode from 'vscode';
import {
    LanguageClient,
    TransportKind
} from 'vscode-languageclient/node';

let client: LanguageClient;

const log = vscode.window.createOutputChannel(
    'Strata Language Server',
    { log: true }
);

export function activate(context: vscode.ExtensionContext) {
    console.log('[Strata] Activating extension...');
    log.appendLine('[Strata] Activating extension...');

    const config = vscode.workspace.getConfiguration('strata');
    const strataPath = config.get<string>('server.path', 'strata');

    console.log(`[Strata] Configured binary path: ${strataPath}`);
    log.appendLine(`[Strata] Configured binary path: ${strataPath}`);

    const serverOptions = {
        command: strataPath,
        args: ['--lsp'],
        transport: TransportKind.stdio
    };

    console.log('[Strata] Server arguments:', serverOptions.args);
    log.appendLine(`[Strata] Server arguments: ${serverOptions.args.join(' ')}`);

    const clientOptions = {
        documentSelector: [
            { scheme: 'file', language: 'strata' }
        ],
        outputChannel: log,
        traceOutputChannel: log
    };

    console.log('[Strata] Document selector configured for language: strata');
    log.appendLine('[Strata] Document selector configured for language: strata');

    console.log('[Strata] Creating LanguageClient...');

    client = new LanguageClient(
        'strata',
        'Strata Language Server',
        serverOptions,
        clientOptions
    );

    console.log('[Strata] LanguageClient created.');
    log.appendLine('[Strata] LanguageClient created.');

    context.subscriptions.push(client, log);

    console.log('[Strata] Starting language server...');
    log.appendLine('[Strata] Starting language server...');

    client.start()
        .then(() => {
            console.log('[Strata] Language server started successfully.');
            log.appendLine('[Strata] Language server started successfully.');
        })
        .catch(error => {
            console.error('[Strata] Failed to start language server:', error);
            log.appendLine(`[Strata] Failed to start language server: ${error}`);
            vscode.window.showErrorMessage(
                `Strata language server failed to start: ${error}`
            );
        });

    context.subscriptions.push(
        vscode.workspace.onDidChangeConfiguration(event => {
            if (event.affectsConfiguration('strata.server.path')) {
                console.log('[Strata] Binary path configuration changed.');
                log.appendLine('[Strata] Binary path configuration changed.');

                const newPath = vscode.workspace
                    .getConfiguration('strata')
                    .get<string>('server.path', 'strata');

                console.log(`[Strata] New binary path: ${newPath}`);
                log.appendLine(`[Strata] New binary path: ${newPath}`);

                client.restart()
                    .then(() => {
                        console.log('[Strata] Language server restarted.');
                        log.appendLine('[Strata] Language server restarted.');
                    })
                    .catch(error => {
                        console.error('[Strata] Failed to restart language server:', error);
                        log.appendLine(`[Strata] Failed to restart language server: ${error}`);
                    });
            }
        })
    );

    console.log('[Strata] Extension activation complete.');
    log.appendLine('[Strata] Extension activation complete.');
}

export async function deactivate() {
    console.log('[Strata] Deactivating extension...');
}
