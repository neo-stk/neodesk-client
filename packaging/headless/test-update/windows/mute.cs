// A "NeoDesk Headless" service that runs and never registers with a server.
using System.ServiceProcess;

class Mute : ServiceBase {
    Mute() { ServiceName = "NeoDesk Headless"; }
    static void Main() { Run(new Mute()); }
}
