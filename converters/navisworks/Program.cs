using NwcIO;
using NwcIO.Scene;
using NavisworksToIfc;

const int UnusableFile = 2;

try
{
    switch (args)
    {
        case ["check", var source, .. var unit]:
            NavisworksFile.Open(source, NamedUnit(unit), withContent: false);
            return 0;
        case ["convert", var source, var ifcPath, var notesPath, var viewpointsPath, .. var unit]:
            var document = NavisworksFile.Open(source, NamedUnit(unit), withContent: true);
            var scene = NavisworksFile.SceneOf(document, Path.GetFileName(source));
            using (var ifc = new StreamWriter(ifcPath))
            {
                File.WriteAllLines(notesPath, new IfcModel(document, scene).Write(ifc));
            }
            File.WriteAllText(viewpointsPath, Viewpoints.JsonOf(scene));
            return 0;
        default:
            Console.Error.WriteLine("usage: navisworks-to-ifc check <file> [unit] | convert <file> <ifc> <notes> <viewpoints> [unit]");
            return 1;
    }
}
catch (Exception error) when (error is InvalidDataException or NotSupportedException)
{
    Console.Error.WriteLine(error.Message);
    return UnusableFile;
}

static NwcLengthUnit? NamedUnit(string[] unit) => unit is [var name]
    ? NavisworksFile.UnitsByName.TryGetValue(name, out var named)
        ? named
        : throw new InvalidDataException($"units of a Navisworks file can be {string.Join(", ", NavisworksFile.UnitsByName.Keys)}")
    : null;
