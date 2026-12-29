using IOScene;
using NwcIO;
using NwcIO.Scene;

namespace NavisworksToIfc;

static class NavisworksFile
{
    public static readonly Dictionary<string, NwcLengthUnit> UnitsByName = new()
    {
        ["inches"] = NwcLengthUnit.Inches,
        ["feet"] = NwcLengthUnit.Feet,
        ["yards"] = NwcLengthUnit.Yards,
        ["millimetres"] = NwcLengthUnit.Millimeters,
        ["centimetres"] = NwcLengthUnit.Centimeters,
        ["metres"] = NwcLengthUnit.Meters,
    };

    static readonly string[] IncompleteDocumentCodes = ["ContainerTrailingGap", "meshes-skipped", "property-scan-failed"];
    static readonly string[] IncompleteSceneCodes = ["unplaced-mesh", "properties-outside-tabs"];

    public static NwcDocument Open(string path, NwcLengthUnit? uploadUnit, bool withContent)
    {
        var document = NwcDocument.Open(path, new NwcReaderOptions
        {
            ReadMeshes = withContent,
            BuildSceneTree = withContent,
            ReadPropertyRecords = withContent,
            ReadMaterials = withContent,
            ReadSavedViewpoints = withContent,
            ReadSelectionSets = false,
            ReadTimeLiner = false,
            KeepStreamCatalog = false,
        });
        // nwcio reads what is left of a cut file and reports the loss as a warning
        RefuseIncomplete(document.Diagnostics
            .Where(diagnostic => IncompleteDocumentCodes.Contains(diagnostic.Code))
            .Select(diagnostic => diagnostic.Message));
        if (document.LengthUnit == NwcLengthUnit.Unknown)
        {
            document.FileInfo.LengthUnit = uploadUnit ?? throw new InvalidDataException(
                "the file does not name its length unit: upload it with a units field, such as units=millimetres");
        }
        else if (uploadUnit is not null && uploadUnit != document.LengthUnit)
        {
            throw new InvalidDataException(
                $"the file's length unit is {NameOf(document.LengthUnit)}, and the units field says {NameOf(uploadUnit.Value)}: send no units field, or the file's own unit");
        }

        return document;
    }

    public static SceneDocument SceneOf(NwcDocument document, string name)
    {
        var result = NwcSceneReader.Read(document, new NwcSceneOptions { ModelKey = name });
        RefuseIncomplete(result.Diagnostics
            .Where(diagnostic => IncompleteSceneCodes.Contains(diagnostic.Code))
            .Select(diagnostic => diagnostic.Message));
        return result.Document;
    }

    static string NameOf(NwcLengthUnit unit) =>
        UnitsByName.FirstOrDefault(named => named.Value == unit).Key ?? unit.ToString();

    static void RefuseIncomplete(IEnumerable<string> losses)
    {
        if (losses.FirstOrDefault() is { } loss)
        {
            throw new InvalidDataException($"a part of the file could not be read: {loss}");
        }
    }
}
